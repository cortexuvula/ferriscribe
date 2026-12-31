//! Orchestrator -- the public face of the sharing layer.
//!
//! Owns the auth proxy (Ollama route), auth proxy (whisper route), mDNS
//! advertiser, pairing service, and whisper-cpp supervisor. `start()` boots
//! all enabled subsystems with synchronous port binding (so conflicts surface
//! immediately); `stop()` tears them down cleanly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::SharingError;
use crate::ai_capabilities::{AiCapabilities, AiCapabilitiesService, AiUpstreamEndpoints};
use crate::auth_proxy::{
    InFlight, ProxyConfig, SttCapabilities, SttEngineCapability, SttRoute, SttRouteError,
    SttRouter, bind_proxy_listener, spawn_auth_proxy_on_listener_with_tls,
    spawn_auth_proxy_with_tls,
};
use crate::mdns::{MdnsAdvertiser, ServerPorts};
use crate::pairing::PairingState;
use crate::tls::{TlsAcceptor, TlsIdentity, TlsListener, build_tls_acceptor};
use crate::token_store::TokenStore;
use crate::upstream::{UpstreamKind, UpstreamTarget, probe_ready, probe_with_backoff};
use crate::whisper_supervisor::WhisperSupervisor;
use medical_core::types::settings::LocalSttEngine;

/// The clinical LLM an office server is itself configured to use, advertised
/// on `/pair/enroll` so a freshly paired client adopts it instead of taking
/// the alphabetically-first model the server offers — which, on a server
/// hosting an OCR model, is the OCR model.
///
/// Optional on the wire in both directions: a server with nothing configured
/// omits the fields, and a client reading an older server's token-only
/// response reads them as "not advertised" instead of failing the pair.
/// Older clients ignore the unknown keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerDefaults {
    /// Provider id the server generates with (`"ollama"` / `"lmstudio"` /
    /// `"omlx"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ai_provider: Option<String>,
    /// Model id the server generates with, on that provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ai_model: Option<String>,
    /// Dedicated OCR model id configured on the server, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ocr_model: Option<String>,
    /// Dedicated translation model id configured on the server, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_translation_model: Option<String>,
}

/// The STT engine an office server has installed BESIDES the one it runs
/// itself. Started lazily, on loopback, when a paired client asks for it —
/// the host's own engine and settings are never touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecondaryEngine {
    /// whisper-server (cached in [`SharingConfig::binary_dir`]) serving this model file.
    Whisper { model_path: PathBuf },
    /// Verified Cohere server `(binary, size, sha256)` serving this model directory.
    Cohere {
        server: (PathBuf, u64, String),
        model_path: PathBuf,
    },
}

impl SecondaryEngine {
    fn model_path(&self) -> &Path {
        match self {
            Self::Whisper { model_path } | Self::Cohere { model_path, .. } => model_path,
        }
    }
}

/// How long a secondary engine that is serving nothing stays loaded.
const SECONDARY_IDLE_AFTER: Duration = Duration::from_secs(15 * 60);
/// Bounded cold start — loading a multi-gigabyte model is not instant.
const SECONDARY_START_TIMEOUT: Duration = Duration::from_secs(60);
/// The requester's bound: the start deadline plus time for the failed
/// start's own cleanup.
const SECONDARY_START_GRACE: Duration = Duration::from_secs(5);
/// How often the idle sweeper looks at the secondary engine.
const SECONDARY_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

fn engine_owner(engine: LocalSttEngine) -> &'static str {
    match engine {
        LocalSttEngine::Whisper => "whisper.cpp",
        LocalSttEngine::Cohere => "cohere",
    }
}

/// Per-request engine selection behind the STT auth proxy.
///
/// The primary engine is the host's own. The secondary, when installed,
/// starts on the first request that asks for it and is evicted once it has
/// served nothing for a while; a request in flight always keeps it loaded.
pub struct SttEngineRouter {
    primary_engine: LocalSttEngine,
    primary_model: String,
    primary_url: String,
    secondary: Option<Arc<LazyEngine>>,
    idle_after: Duration,
    sweep_interval: Duration,
}

impl std::fmt::Debug for SttEngineRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SttEngineRouter")
            .field("primary_engine", &self.primary_engine)
            .field("secondary", &self.secondary.as_ref().map(|s| s.engine))
            .finish()
    }
}

/// The secondary engine and its one supervised child process.
struct LazyEngine {
    engine: LocalSttEngine,
    model: String,
    url: String,
    supervisor: Arc<WhisperSupervisor>,
    probe: reqwest::Client,
    /// Serializes cold start, eviction and shutdown, so concurrent callers
    /// await a single spawn and no teardown races a start.
    lifecycle: tokio::sync::Mutex<()>,
    /// Set by [`SttEngineRouter::shutdown`]: a cold start in progress gives
    /// up instead of holding `stop()` for its whole readiness window.
    stopped: AtomicBool,
    state: std::sync::Mutex<EngineState>,
    /// Test seam, the `before_watcher_bind` idiom: pauses a cold start at a
    /// chosen instant so a test can cancel its requester right there.
    #[cfg(test)]
    pause: std::sync::Mutex<StartPauseHook>,
}

/// `(instant, "the start has arrived", "the test lets it continue")`.
#[cfg(test)]
type StartPauseHook = Option<(
    StartPause,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
)>;

/// The two instants of a cold start at which a requester can leave AFTER
/// the wait loop's last look — the windows a controlled test pauses.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum StartPause {
    /// The engine just answered the readiness probe.
    ProbeSucceeded,
    /// The start is about to mark the engine running.
    BeforeMarkedReady,
}

#[cfg(test)]
impl LazyEngine {
    async fn pause_at(&self, at: StartPause) {
        let pause = self.pause.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((pause_at, entered, release)) = pause
            && pause_at == at
        {
            entered.notify_one();
            release.notified().await;
        }
    }
}

#[derive(Default)]
struct EngineState {
    running: bool,
    in_flight: usize,
    /// Requesters currently waiting for the engine through `route` — a
    /// cold start is only worth finishing while at least one remains.
    interested: usize,
    /// Start of the current quiet stretch — reset whenever a request finishes.
    idle_since: Option<Instant>,
}

/// A requester waiting for the engine. Created by `route` before the
/// reservation is awaited and dropped when that await ends — by a result OR
/// by the requester's future being cancelled — so a cold start can tell
/// whether anybody is still waiting for it.
struct Interest(Arc<LazyEngine>);

impl Interest {
    fn new(engine: &Arc<LazyEngine>) -> Self {
        engine.state().interested += 1;
        Self(Arc::clone(engine))
    }
}

impl Drop for Interest {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.interested = state.interested.saturating_sub(1);
    }
}

impl LazyEngine {
    fn state(&self) -> std::sync::MutexGuard<'_, EngineState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reserve this engine for one request: start it if it is not running.
    async fn acquire(self: Arc<Self>) -> Result<SttRoute, SttRouteError> {
        // One caller at a time owns the child's lifecycle, so concurrent
        // cold starts queue behind a single spawn instead of racing one.
        let _lifecycle = self.lifecycle.lock().await;
        if self.stopped.load(Ordering::SeqCst) {
            return Err(SttRouteError::StartFailed);
        }
        if !self.state().running && !self.cold_start().await {
            return Err(SttRouteError::StartFailed);
        }
        self.state().in_flight += 1;
        let engine = Arc::clone(&self);
        Ok(SttRoute {
            engine: self.engine.as_str(),
            backend_url: self.url.clone(),
            in_flight: Some(InFlight::new(move || engine.release())),
        })
    }

    /// Start the engine and wait until it answers its readiness probe.
    ///
    /// ONE deadline bounds the whole operation — spawning, whatever binary
    /// preparation `start()` does, and the readiness wait — and every way
    /// out but success reaps whatever may have been spawned.
    async fn cold_start(&self) -> bool {
        let ready = tokio::time::timeout(SECONDARY_START_TIMEOUT, async {
            // Inventory promised Whisper only with a cached binary. If that
            // no longer holds, refuse: `start()` would otherwise replace or
            // download it — on a client's request.
            if self.engine == LocalSttEngine::Whisper && !self.supervisor.binary_cached() {
                tracing::warn!(
                    engine = self.engine.as_str(),
                    "sharing: secondary STT engine binary is no longer cached for the \
                     current manifest; restart Office Sharing to re-check it"
                );
                return false;
            }
            if let Err(e) = self.supervisor.start().await {
                tracing::warn!(
                    engine = self.engine.as_str(),
                    error = %e,
                    "sharing: secondary STT engine could not be spawned"
                );
                return false;
            }
            self.wait_ready().await
        })
        .await
        .unwrap_or(false);
        #[cfg(test)]
        self.pause_at(StartPause::BeforeMarkedReady).await;
        if ready {
            // THE recheck. Every await of the start is over, so this is the
            // first instant at which nothing can change afterwards: a
            // requester that left at any point during the start — including
            // after the wait loop's last look — is caught here, and nobody
            // waiting means nobody will ever use this engine.
            let nobody_waiting = {
                let mut state = self.state();
                state.running = true;
                state.idle_since = Some(Instant::now());
                state.interested == 0
            };
            if nobody_waiting {
                self.stop("nobody is waiting for it").await;
                return false;
            }
            tracing::info!(
                engine = self.engine.as_str(),
                "sharing: secondary STT engine ready"
            );
        } else {
            self.stop("did not become ready").await;
        }
        ready
    }

    /// Poll the readiness probe until the engine answers, the child exits,
    /// or the service stops. The caller's deadline bounds the time spent.
    async fn wait_ready(&self) -> bool {
        let target = UpstreamTarget::new(UpstreamKind::Whisper, &self.url);
        loop {
            let nobody_waiting = self.state().interested == 0;
            if self.stopped.load(Ordering::SeqCst)
                || self.supervisor.startup_child_exited()
                || nobody_waiting
            {
                return false;
            }
            if probe_ready(&self.probe, &target).await {
                if self.supervisor.startup_child_exited() {
                    continue;
                }
                #[cfg(test)]
                self.pause_at(StartPause::ProbeSucceeded).await;
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A request finished using the engine.
    fn release(&self) {
        let mut state = self.state();
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 {
            state.idle_since = Some(Instant::now());
        }
    }

    /// Stop the child and forget it. Unconditional on purpose: a cold start
    /// abandoned mid-way can leave a child the `running` flag never saw.
    async fn stop(&self, reason: &'static str) {
        self.supervisor.stop().await;
        let mut state = self.state();
        state.running = false;
        state.idle_since = None;
        // `in_flight` and `interested` count live guards, which may outlive
        // this stop (requests still streaming, requesters still queued); they
        // are left to bring their own counts down.
        tracing::info!(
            engine = self.engine.as_str(),
            reason,
            "sharing: secondary STT engine stopped"
        );
    }
}

impl SttEngineRouter {
    fn new(config: &SharingConfig, primary_engine: LocalSttEngine) -> Self {
        let port = config.secondary_internal_port;
        let secondary = config.secondary_engine.as_ref().map(|engine| {
            let supervisor = match engine {
                SecondaryEngine::Whisper { model_path } => {
                    WhisperSupervisor::new(config.binary_dir.clone(), model_path.clone(), port)
                }
                SecondaryEngine::Cohere { server, model_path } => {
                    WhisperSupervisor::cohere_verified(
                        server.0.clone(),
                        server.1,
                        server.2.clone(),
                        model_path.clone(),
                        port,
                        config.cohere_runtime_verifier.clone(),
                    )
                }
            };
            let supervisor = Arc::new(supervisor);
            Arc::new(LazyEngine {
                engine: primary_engine.other(),
                model: whisper_model_label(engine.model_path()).to_string(),
                url: format!("http://127.0.0.1:{port}"),
                supervisor,
                probe: reqwest::Client::builder()
                    .connect_timeout(Duration::from_millis(100))
                    .timeout(Duration::from_millis(250))
                    .build()
                    .unwrap_or_default(),
                lifecycle: Mutex::new(()),
                stopped: AtomicBool::new(false),
                state: std::sync::Mutex::new(EngineState::default()),
                #[cfg(test)]
                pause: std::sync::Mutex::new(None),
            })
        });
        Self {
            primary_model: whisper_model_label(&config.whisper_model_path),
            primary_url: format!("http://127.0.0.1:{}", config.whisper_internal_port),
            primary_engine,
            secondary,
            idle_after: SECONDARY_IDLE_AFTER,
            sweep_interval: SECONDARY_SWEEP_INTERVAL,
        }
    }

    /// Stop the secondary engine, whatever it is doing. Idempotent; the
    /// service stays closed to it until the next `reopen()`.
    pub async fn shutdown(&self) {
        if let Some(secondary) = &self.secondary {
            secondary.stopped.store(true, Ordering::SeqCst);
            let _lifecycle = secondary.lifecycle.lock().await;
            secondary.stop("sharing stopped").await;
        }
    }

    /// A (re)start of sharing re-enables the secondary engine.
    pub fn reopen(&self) {
        if let Some(secondary) = &self.secondary {
            secondary.stopped.store(false, Ordering::SeqCst);
        }
    }

    /// End the secondary's supervision without an async context — the
    /// service that owns it is being dropped.
    pub fn abort_secondary(&self) {
        if let Some(secondary) = &self.secondary {
            secondary.supervisor.abort_supervision();
        }
    }

    fn model_of(&self, engine: LocalSttEngine) -> String {
        match self.secondary.as_ref() {
            Some(secondary) if secondary.engine == engine => secondary.model.clone(),
            _ => self.primary_model.clone(),
        }
    }

    /// Evict the secondary engine once it has served nothing for the idle
    /// window. A request in flight always keeps it loaded.
    pub async fn evict_if_idle(&self) {
        let Some(secondary) = &self.secondary else {
            return;
        };
        // A cold start or teardown in progress owns the engine: look again
        // on the next pass rather than wait behind it.
        let Ok(_lifecycle) = secondary.lifecycle.try_lock() else {
            return;
        };
        let idle = {
            let state = secondary.state();
            state.running
                && state.in_flight == 0
                && state
                    .idle_since
                    .is_some_and(|since| since.elapsed() >= self.idle_after)
        };
        if idle {
            secondary.stop("idle").await;
        }
    }

    /// Background task that runs [`Self::evict_if_idle`] every sweep
    /// interval, so a quiet engine's memory comes back without a new request.
    pub fn spawn_idle_sweeper(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let router = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(router.sweep_interval);
            tick.tick().await; // the first tick completes immediately
            loop {
                tick.tick().await;
                router.evict_if_idle().await;
            }
        })
    }
}

#[async_trait]
impl SttRouter for SttEngineRouter {
    async fn route(&self, requested: Option<LocalSttEngine>) -> Result<SttRoute, SttRouteError> {
        // No header is the v0.88.x wire shape: the host's own engine.
        let engine = requested.unwrap_or(self.primary_engine);
        if engine == self.primary_engine {
            return Ok(SttRoute {
                engine: self.primary_engine.as_str(),
                backend_url: self.primary_url.clone(),
                in_flight: None,
            });
        }
        let secondary = self
            .secondary
            .as_ref()
            .filter(|secondary| secondary.engine == engine)
            .ok_or(SttRouteError::Unavailable)?;
        // A requester waiting for the engine keeps the cold start worth
        // finishing. If the last one goes away mid-start, the start is
        // abandoned and its child reaped — never left running for nobody.
        let _interest = Interest::new(secondary);
        // The reservation — a cold start included — is owned by a task, not
        // by the requesting future: a requester that goes away mid-start can
        // neither strand a half-started child nor let a later one race a
        // second spawn.
        let reservation = tokio::spawn(Arc::clone(secondary).acquire());
        tokio::time::timeout(SECONDARY_START_TIMEOUT + SECONDARY_START_GRACE, reservation)
            .await
            .ok()
            .and_then(|reservation| reservation.ok())
            .unwrap_or(Err(SttRouteError::StartFailed))
    }

    fn capabilities(&self) -> SttCapabilities {
        let installed = |engine: LocalSttEngine| {
            engine == self.primary_engine
                || self
                    .secondary
                    .as_ref()
                    .is_some_and(|secondary| secondary.engine == engine)
        };
        let engines = [LocalSttEngine::Whisper, LocalSttEngine::Cohere].map(|engine| {
            let active = engine == self.primary_engine;
            let available = installed(engine);
            // The primary is up whenever the proxy is serving at all.
            let running = active
                || self.secondary.as_ref().is_some_and(|secondary| {
                    secondary.engine == engine && secondary.state().running
                });
            SttEngineCapability::new(engine, &self.model_of(engine), available, active, running)
        });
        SttCapabilities {
            active_engine: self.primary_engine.as_str().into(),
            engines: engines.to_vec(),
        }
    }

    fn model_listing(&self) -> Vec<(String, String)> {
        let mut entries = vec![(
            self.primary_model.clone(),
            engine_owner(self.primary_engine).to_string(),
        )];
        if let Some(secondary) = &self.secondary {
            entries.push((
                secondary.model.clone(),
                engine_owner(secondary.engine).to_string(),
            ));
        }
        entries
    }
}

/// Top-level configuration for the sharing subsystem.
///
/// Created by `src-tauri` from persisted user settings and passed to
/// [`SharingService::new`]. Sensitive fields (`token_store_key`,
/// `whisper_internal_api_key`) are redacted in [`Debug`] output.
#[derive(Clone)]
pub struct SharingConfig {
    /// Human-readable server name broadcast via mDNS and embedded in the QR URL.
    pub friendly_name: String,
    /// Public listener port for the Ollama auth proxy (default 11435).
    pub ollama_proxy_port: u16,
    /// Public listener port for the whisper auth proxy (default 8081).
    pub whisper_proxy_port: u16,
    /// Listener port for the pairing HTTP service (default 11436).
    pub pairing_port: u16,
    /// Loopback-only port where whisper-server listens (default 8080). Not exposed to the LAN.
    pub whisper_internal_port: u16,
    /// Local LM Studio listener port (typically 1234). `Some` when LM Studio
    /// is detected at config time; `None` skips wiring an LM Studio proxy.
    pub lmstudio_internal_port: Option<u16>,
    /// Public auth-proxy listener for LM Studio (typically 1235). Advertised
    /// to clients via mDNS / QR. Always paired with `lmstudio_internal_port`.
    pub lmstudio_proxy_port: Option<u16>,
    /// Local oMLX listener port (typically 8000). `Some` when oMLX is a
    /// candidate (office mode default); `None` skips wiring an oMLX proxy.
    pub omlx_internal_port: Option<u16>,
    /// Public auth-proxy listener for oMLX (typically 8001). Advertised to
    /// clients via mDNS / QR only once the upstream is actually ready. Always
    /// paired with `omlx_internal_port`.
    pub omlx_proxy_port: Option<u16>,
    /// Vocabulary CRUD HTTP API port (typically 11437). The HTTP server
    /// itself lives in the Tauri layer because it needs the SQLCipher pool;
    /// the sharing crate just records the port so it gets advertised via
    /// mDNS / QR alongside the rest.
    pub vocab_port: u16,
    /// Filesystem path for the SQLCipher-encrypted token store database.
    pub token_store_path: PathBuf,
    /// 32-byte SQLCipher encryption key. Derived by `medical-security` from the OS keychain.
    pub token_store_key: [u8; 32],
    /// Directory for whisper-server binary downloads.
    pub binary_dir: PathBuf,
    /// Verified bundled Cohere server; None selects Whisper.
    pub cohere_server_binary: Option<(PathBuf, u64, String)>,
    /// Compiled-provenance verifier for every native runtime dependency.
    pub cohere_runtime_verifier: Option<crate::whisper_supervisor::RuntimeVerifier>,
    /// Path to the whisper.cpp model file (`.bin`).
    pub whisper_model_path: PathBuf,
    /// Static API key injected into whisper-server requests as `Authorization: Bearer <key>`.
    pub whisper_internal_api_key: String,
    /// Crate version string, broadcast in mDNS TXT records and `/info` responses.
    pub version: String,
    /// The server's own clinical LLM, seeded from the host's AppConfig and
    /// advertised on `/pair/enroll`. Replaced at runtime through
    /// [`SharingService::set_default_ai`] when the host's settings change.
    pub defaults: ServerDefaults,
    /// The installed engine that is NOT the host's own, when the host has
    /// both. Served lazily to paired clients that ask for it. `None` (the
    /// default) is a single-engine server whose proxy behaves as before.
    pub secondary_engine: Option<SecondaryEngine>,
    /// Loopback-only port for the lazily started secondary engine (default
    /// 8082). Never exposed to the LAN — clients reach it through the
    /// whisper auth proxy on `whisper_proxy_port`.
    pub secondary_internal_port: u16,
    /// Optional private (`0700`) directory where the Office Server persists
    /// its self-signed TLS certificate and `0600` private key. When `Some`,
    /// the pairing service and all auth proxies serve HTTPS and advertise
    /// the certificate's `sha256:<hex>` fingerprint. When `None` (default),
    /// listeners stay plaintext HTTP for backward-compatible unit fixtures.
    pub tls_dir: Option<PathBuf>,
}

impl std::fmt::Debug for SharingConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharingConfig")
            .field("friendly_name", &self.friendly_name)
            .field("ollama_proxy_port", &self.ollama_proxy_port)
            .field("whisper_proxy_port", &self.whisper_proxy_port)
            .field("pairing_port", &self.pairing_port)
            .field("whisper_internal_port", &self.whisper_internal_port)
            .field("lmstudio_internal_port", &self.lmstudio_internal_port)
            .field("lmstudio_proxy_port", &self.lmstudio_proxy_port)
            .field("omlx_internal_port", &self.omlx_internal_port)
            .field("omlx_proxy_port", &self.omlx_proxy_port)
            .field("vocab_port", &self.vocab_port)
            .field("token_store_path", &self.token_store_path)
            .field("token_store_key", &"<redacted: 32 bytes>")
            .field("binary_dir", &self.binary_dir)
            .field("whisper_model_path", &self.whisper_model_path)
            .field("whisper_internal_api_key", &"<redacted>")
            .field("version", &self.version)
            .field("defaults", &self.defaults)
            .field("secondary_engine", &self.secondary_engine)
            .field("secondary_internal_port", &self.secondary_internal_port)
            .field("tls_dir", &self.tls_dir)
            .finish()
    }
}

impl SharingConfig {
    /// The STT engine this office-server config runs as its eager primary child.
    pub fn primary_stt_engine(&self) -> LocalSttEngine {
        if self.cohere_server_binary.is_some() {
            LocalSttEngine::Cohere
        } else {
            LocalSttEngine::Whisper
        }
    }
}

impl Default for SharingConfig {
    fn default() -> Self {
        Self {
            friendly_name: "FerriScribe Server".to_string(),
            ollama_proxy_port: 11435,
            whisper_proxy_port: 8081,
            pairing_port: 11436,
            whisper_internal_port: 8080,
            lmstudio_internal_port: None,
            lmstudio_proxy_port: None,
            omlx_internal_port: None,
            omlx_proxy_port: None,
            vocab_port: 11437,
            token_store_path: PathBuf::new(),
            token_store_key: [0u8; 32],
            binary_dir: PathBuf::new(),
            cohere_server_binary: None,
            cohere_runtime_verifier: None,
            whisper_model_path: PathBuf::new(),
            whisper_internal_api_key: String::new(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            defaults: ServerDefaults::default(),
            secondary_engine: None,
            secondary_internal_port: 8082,
            tls_dir: None,
        }
    }
}

/// Snapshot of the sharing subsystem's health.
///
/// Returned by [`SharingService::status`] and serialized to the Svelte
/// frontend via Tauri commands. All `*_ok` booleans are `true` only while the
/// orchestrator is running.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SharingStatus {
    /// `true` when `start()` has been called and `stop()` has not.
    pub enabled: bool,
    /// `true` when the Ollama auth proxy is running.
    pub ollama_ok: bool,
    /// `true` when the whisper auth proxy and supervisor are running.
    pub whisper_ok: bool,
    pub stt_engine: String,
    pub stt_model: String,
    /// True only when LM Studio's local server was detected at Start sharing
    /// time and the auth proxy was wired up. False when LM Studio wasn't
    /// running at config time -- clients won't see LM Studio models in that
    /// case until the user Stops + Starts sharing with LM Studio running.
    pub lmstudio_ok: bool,
    /// True only when oMLX's local server answered the readiness probe (at
    /// start time or via the ReadinessWatcher) and its auth proxy is wired
    /// up. Mirrors `lmstudio_ok`.
    pub omlx_ok: bool,
    /// `true` when the mDNS advertiser is active.
    pub mdns_ok: bool,
    /// `true` when the pairing HTTP service is running.
    pub pairing_ok: bool,
    /// Number of non-revoked paired clients in the token store.
    pub paired_clients: u32,
}

/// Per-upstream readiness snapshot, read by `status()` and updated by the
/// ReadinessWatcher and the start gate.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProbeState {
    /// Upstream is part of this server's config (e.g. LM Studio is always a
    /// candidate in office mode). When false the upstream is ignored entirely.
    pub configured: bool,
    /// Auth proxy is currently listening for this upstream.
    pub proxy_bound: bool,
    /// Most recent probe succeeded.
    pub last_probe_ok: bool,
    /// When the most recent probe ran.
    pub last_probe_at: Option<Instant>,
}

/// Readiness cache keyed by upstream kind.
pub type ReadinessState = HashMap<UpstreamKind, ProbeState>;

/// Top-level orchestrator for all sharing subsystems.
///
/// Owns the token store, pairing state, whisper supervisor, mDNS advertiser,
/// and auth proxy join handles. `start()` boots everything in dependency
/// order (bind listeners first so port conflicts surface immediately);
/// `stop()` tears down in reverse order.
///
/// Designed to be held behind an `Arc` and shared across Tauri command
/// handlers. All methods are `&self` (interior mutability via `Mutex`).
pub struct SharingService {
    config: SharingConfig,
    store: Arc<TokenStore>,
    pairing: Arc<PairingState>,
    whisper: Arc<WhisperSupervisor>,
    /// Engine routing behind the STT auth proxy: the host's own engine plus
    /// the lazily served secondary, when one is installed.
    stt_engines: Arc<SttEngineRouter>,
    mdns: Mutex<Option<MdnsAdvertiser>>,
    handles: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    running: Mutex<bool>,
    watcher: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    watcher_stop: tokio::sync::watch::Sender<bool>,
    watcher_pass: Mutex<()>,
    #[cfg(test)]
    before_watcher_bind:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// True only while `start_with_gate` is in progress. Held across the
    /// multi-second gate + probe awaits so a concurrent `start()` call is a
    /// no-op. Unlike `running`, this is NOT read by `status()`/the watcher, so
    /// those don't freeze during startup.
    starting: Mutex<bool>,
    /// Per-upstream readiness cache. Drives honest `status()` and live
    /// AI capability discovery (`GET :11436/v1/ai/capabilities`).
    readiness: Arc<tokio::sync::RwLock<ReadinessState>>,
    /// Live snapshot served by `GET :11436/info`. Behind `Arc` so it can be
    /// cloned into the spawned pairing task (Tailscale discovery path).
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    /// Live `/pair/enroll` advertisement: the host's clinical LLM. Behind an
    /// `Arc` like `info`, so the pairing task serves a refreshed value
    /// without a restart.
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    /// Live loopback model prober and capability assembler backing
    /// `GET :11436/v1/ai/capabilities`.
    ai_capabilities: Arc<AiCapabilitiesService>,
    /// Watch channel: a new `ReadinessState` is sent whenever the ready set
    /// changes. The Tauri layer forwards changes to a frontend event.
    readiness_tx: tokio::sync::watch::Sender<ReadinessState>,
    /// Honest pairing-server liveness: set when the pairing HTTP task is
    /// spawned, cleared when its serve loop exits (crash or abort). Drives
    /// `SharingStatus::pairing_ok` — previously a plain mirror of `running`
    /// that reported a dead pairing server as healthy.
    pairing_alive: Arc<std::sync::atomic::AtomicBool>,
    /// Persisted self-signed TLS identity when `SharingConfig::tls_dir` is set.
    tls_identity: Option<TlsIdentity>,
    /// Shared TLS acceptor passed to the pairing service, auth proxies, and
    /// vocab API when TLS is enabled.
    tls_acceptor: Option<TlsAcceptor>,
    // Unit fixtures retain the original sockets; clones go to the real servers.
    #[cfg(test)]
    test_listeners: HashMap<u16, std::net::TcpListener>,
}

/// One upstream's start-gate outcome: the pre-bound proxy listener, whether
/// the readiness probe passed, and the loopback backend URL the proxy should
/// forward to. Unready or unconfigured entries are simply skipped (their
/// listener drops, freeing the port).
struct GateOutcome {
    kind: UpstreamKind,
    listener: Option<tokio::net::TcpListener>,
    ready: bool,
    backend: String,
}

/// Model id the whisper auth proxy reports on the synthetic `/v1/models`
/// route. Derived from the model file name (`ggml-large-v3-turbo.bin` →
/// `large-v3-turbo`) so the client's Test Connection names the model that is
/// actually being served.
fn whisper_model_label(model_path: &std::path::Path) -> String {
    let name = model_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("whisper");
    let name = name.strip_prefix("ggml-").unwrap_or(name);
    name.strip_suffix(".bin").unwrap_or(name).to_string()
}

impl SharingService {
    fn stt_engine(&self) -> &'static str {
        if self.config.cohere_server_binary.is_some() {
            "cohere"
        } else {
            "whisper"
        }
    }

    /// Pre-bind an OPTIONAL provider's proxy port (LM Studio, oMLX). Unlike the
    /// core proxies, a busy port is not fatal to Start sharing — the office
    /// server can still serve the other providers, and the ReadinessWatcher
    /// retries this bind on later passes once the port frees up.
    async fn bind_optional_listener(
        &self,
        port: u16,
        provider_label: &str,
    ) -> Option<tokio::net::TcpListener> {
        match self.bind_listener(port).await {
            Ok(l) => Some(l),
            Err(e) => {
                tracing::warn!(
                    port,
                    provider = provider_label,
                    error = %e,
                    "sharing: optional proxy port busy; skipping (ReadinessWatcher retries later)"
                );
                None
            }
        }
    }

    async fn bind_listener(&self, port: u16) -> crate::Result<tokio::net::TcpListener> {
        #[cfg(test)]
        if let Some(listener) = self.test_listener(port)? {
            return Ok(listener);
        }
        bind_proxy_listener(port).await
    }

    #[cfg(test)]
    fn test_listener(&self, port: u16) -> crate::Result<Option<tokio::net::TcpListener>> {
        self.test_listeners
            .get(&port)
            .map(|listener| {
                listener
                    .try_clone()
                    .and_then(tokio::net::TcpListener::from_std)
                    .map_err(|e| SharingError::AuthProxy(format!("fixture listener {port}: {e}")))
            })
            .transpose()
    }

    async fn spawn_proxy(&self, config: ProxyConfig) -> crate::Result<tokio::task::JoinHandle<()>> {
        let tls = self.tls_acceptor.clone();
        #[cfg(test)]
        if let Some(listener) = self.test_listener(config.listen_port)? {
            return spawn_auth_proxy_on_listener_with_tls(
                listener,
                config,
                self.store.clone(),
                tls,
            )
            .await;
        }
        spawn_auth_proxy_with_tls(config, self.store.clone(), tls).await
    }

    /// Create a new sharing service from the given config.
    ///
    /// Opens (or creates) the token store database on disk. Does not start
    /// any listeners -- call [`start`](Self::start) for that.
    pub fn new(config: SharingConfig) -> Result<Self, SharingError> {
        let store = Arc::new(
            TokenStore::open(&config.token_store_path, &config.token_store_key)
                .map_err(|e| SharingError::TokenStore(e.to_string()))?,
        );
        let pairing = Arc::new(PairingState::new(store.clone()));
        let whisper = Arc::new(
            if let Some((binary, size, hash)) = &config.cohere_server_binary {
                WhisperSupervisor::cohere_verified(
                    binary.clone(),
                    *size,
                    hash.clone(),
                    config.whisper_model_path.clone(),
                    config.whisper_internal_port,
                    config.cohere_runtime_verifier.clone(),
                )
            } else {
                WhisperSupervisor::new(
                    config.binary_dir.clone(),
                    config.whisper_model_path.clone(),
                    config.whisper_internal_port,
                )
            },
        );
        let primary_engine = config.primary_stt_engine();
        let stt_engines = Arc::new(SttEngineRouter::new(&config, primary_engine));
        let mut readiness: ReadinessState = HashMap::new();
        readiness.insert(
            UpstreamKind::Ollama,
            ProbeState {
                configured: true,
                proxy_bound: false,
                last_probe_ok: false,
                last_probe_at: None,
            },
        );
        readiness.insert(
            UpstreamKind::Whisper,
            ProbeState {
                configured: true,
                proxy_bound: false,
                last_probe_ok: false,
                last_probe_at: None,
            },
        );
        readiness.insert(
            UpstreamKind::LmStudio,
            ProbeState {
                configured: config.lmstudio_proxy_port.is_some(),
                proxy_bound: false,
                last_probe_ok: false,
                last_probe_at: None,
            },
        );
        readiness.insert(
            UpstreamKind::Omlx,
            ProbeState {
                configured: config.omlx_proxy_port.is_some(),
                proxy_bound: false,
                last_probe_ok: false,
                last_probe_at: None,
            },
        );
        let (tls_identity, tls_acceptor) = match config.tls_dir.as_deref() {
            Some(dir) => {
                let identity = TlsIdentity::load_or_generate(dir)?;
                let acceptor = build_tls_acceptor(&identity)?;
                tracing::info!(
                    fingerprint = %identity.fingerprint(),
                    "sharing: pinned TLS enabled for Office Server"
                );
                (Some(identity), Some(acceptor))
            }
            None => (None, None),
        };
        let tls_fingerprint = tls_identity.as_ref().map(|id| id.fingerprint().to_string());
        let info = InfoSnapshot {
            host: config.friendly_name.clone(),
            version: config.version.clone(),
            ports: ServerPorts {
                ollama: Some(config.ollama_proxy_port),
                whisper: Some(config.whisper_proxy_port),
                // LM Studio / oMLX advertised only once ready (see watcher).
                lmstudio: None,
                omlx: None,
                pairing: Some(config.pairing_port),
                vocab: Some(config.vocab_port),
            },
            // Discovered once on the first rebuild_info_snapshot pass.
            tailscale: None,
            tls_fingerprint,
        };
        let (readiness_tx, _rx) = tokio::sync::watch::channel(readiness.clone());
        let readiness = Arc::new(tokio::sync::RwLock::new(readiness));
        let defaults = Arc::new(tokio::sync::RwLock::new(config.defaults.clone()));
        let ai_capabilities = Arc::new(AiCapabilitiesService::new(
            readiness.clone(),
            defaults.clone(),
            AiUpstreamEndpoints::from_sharing_config(&config),
        ));
        Ok(Self {
            config,
            store,
            pairing,
            whisper,
            stt_engines,
            mdns: Mutex::new(None),
            handles: Mutex::new(Vec::new()),
            running: Mutex::new(false),
            watcher: std::sync::Mutex::new(None),
            watcher_stop: tokio::sync::watch::channel(false).0,
            watcher_pass: Mutex::new(()),
            #[cfg(test)]
            before_watcher_bind: std::sync::Mutex::new(None),
            starting: Mutex::new(false),
            readiness,
            info: Arc::new(tokio::sync::RwLock::new(info)),
            defaults,
            ai_capabilities,
            readiness_tx,
            pairing_alive: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tls_identity,
            tls_acceptor,
            #[cfg(test)]
            test_listeners: HashMap::new(),
        })
    }

    /// Borrow the Office Server's pinned TLS certificate fingerprint
    /// (`"sha256:<64-lowercase-hex>"`), or `None` when TLS is disabled.
    pub fn tls_fingerprint(&self) -> Option<&str> {
        self.tls_identity.as_ref().map(TlsIdentity::fingerprint)
    }

    /// Clone the Office Server's [`TlsAcceptor`] for sharing with sibling
    /// listeners (such as the vocab/sync API), or `None` when TLS is disabled.
    pub fn tls_acceptor(&self) -> Option<TlsAcceptor> {
        self.tls_acceptor.clone()
    }

    /// Borrow the loaded/generated [`TlsIdentity`], or `None` when TLS is
    /// disabled.
    pub fn tls_identity(&self) -> Option<&TlsIdentity> {
        self.tls_identity.as_ref()
    }

    /// Clone the [`PairingState`] handle (for issuing/validating codes from
    /// Tauri commands).
    pub fn pairing_state(&self) -> Arc<PairingState> {
        self.pairing.clone()
    }

    /// Clone the [`TokenStore`] handle (for listing/revoking clients from
    /// Tauri commands).
    pub fn token_store(&self) -> Arc<TokenStore> {
        self.store.clone()
    }

    /// Borrow the active config.
    pub fn config(&self) -> &SharingConfig {
        &self.config
    }

    /// The clinical-LLM defaults currently advertised on `/pair/enroll`.
    pub async fn default_ai(&self) -> ServerDefaults {
        self.defaults.read().await.clone()
    }

    /// Replace the clinical-LLM defaults advertised on `/pair/enroll`.
    ///
    /// The host's settings-save hook calls this, so a server that keeps
    /// running while its operator changes provider or model advertises the
    /// new choice to the next client that pairs — no Stop + Start needed.
    pub async fn set_default_ai(&self, defaults: ServerDefaults) {
        *self.defaults.write().await = defaults;
    }

    /// Subscribe to readiness changes. A new `ReadinessState` is sent whenever
    /// the ready set of upstreams changes (an upstream binds or goes down).
    /// The Tauri layer forwards these to a frontend event.
    pub fn readiness_changes(&self) -> tokio::sync::watch::Receiver<ReadinessState> {
        self.readiness_tx.subscribe()
    }

    /// Start all sharing subsystems with the default 5s readiness gate.
    ///
    /// See [`start_with_gate`](Self::start_with_gate) for details.
    pub async fn start(&self) -> Result<(), SharingError> {
        self.start_with_gate(std::time::Duration::from_secs(5))
            .await
    }

    /// Start sharing, gating each upstream's proxy binding behind a readiness
    /// probe. Upstreams that answer within `gate` get their auth proxy bound
    /// and appear in the mDNS TXT + /info snapshot at advertisement time.
    /// Upstreams still unreachable after the gate are NOT bound — they are
    /// brought online later by the ReadinessWatcher (Task 5).
    ///
    /// Pre-binds all proxy ports up front so port conflicts surface as `Err`
    /// immediately, then drops the listeners for unready upstreams at the end
    /// of the gate (so the port is free again if the upstream never comes up).
    ///
    /// Idempotent: calling when already running is a no-op.
    pub async fn start_with_gate(&self, gate: std::time::Duration) -> Result<(), SharingError> {
        // Hold `starting` across the multi-second gate+probe so a concurrent
        // start() is a no-op, but DON'T hold `running` — that would freeze
        // status()/watcher for the duration of the gate.
        {
            let mut starting = self.starting.lock().await;
            if *starting {
                return Ok(());
            }
            // Also bail if already fully running.
            if *self.running.lock().await {
                return Ok(());
            }
            *starting = true;
        }
        // Guard RAII: clear `starting` on every exit path (Ok or Err).
        struct StartingGuard<'a>(&'a Mutex<bool>);
        impl Drop for StartingGuard<'_> {
            fn drop(&mut self) {
                // Best-effort; try_lock avoids deadlocking if a panic left a
                // guard held, and the only failure mode is the flag staying
                // true (which just blocks a redundant re-start).
                if let Ok(mut g) = self.0.try_lock() {
                    *g = false;
                }
            }
        }
        let _guard = StartingGuard(&self.starting);
        // A restart of a stopped service re-enables its secondary engine and
        // clears any previous watcher stop signal.
        self.stt_engines.reopen();
        self.watcher_stop.send_replace(false);

        // 1. Pre-bind all proxy listeners so port conflicts surface as Err now.
        //    We hold them until the gate decides which to keep. The core
        //    proxies (Ollama, whisper) stay fatal — sharing without them
        //    serves nothing. The optional providers (LM Studio, oMLX) degrade
        //    instead: a busy port is logged and skipped, and the
        //    ReadinessWatcher retries the bind on later passes once the port
        //    frees up.
        let ollama_listener = self.bind_listener(self.config.ollama_proxy_port).await?;
        let whisper_listener = self.bind_listener(self.config.whisper_proxy_port).await?;
        let lmstudio_listener = match (
            self.config.lmstudio_internal_port,
            self.config.lmstudio_proxy_port,
        ) {
            (Some(_), Some(proxy)) => self.bind_optional_listener(proxy, "LM Studio").await,
            _ => None,
        };
        let omlx_listener = match (self.config.omlx_internal_port, self.config.omlx_proxy_port) {
            (Some(_), Some(proxy)) => self.bind_optional_listener(proxy, "oMLX").await,
            _ => None,
        };

        // 2. Whisper child — always start (in-process, supervised). If any
        //    later step fails after this, stop whisper so we don't orphan it.
        if let Err(e) = self.whisper.start().await {
            return Err(SharingError::WhisperSupervisor(e.to_string()));
        }

        // 3. GATE: probe each upstream concurrently.
        let client = match reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(3))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                self.cleanup_partial_start().await;
                return Err(SharingError::AuthProxy(e.to_string()));
            }
        };
        let deadline = tokio::time::Instant::now() + gate;

        let ollama_target = UpstreamTarget::new(UpstreamKind::Ollama, "http://127.0.0.1:11434");
        let whisper_target = UpstreamTarget::new(
            UpstreamKind::Whisper,
            format!("http://127.0.0.1:{}", self.config.whisper_internal_port),
        );

        let (ollama_ready, whisper_ready, lmstudio_ready, omlx_ready) = {
            let lmstudio_target = self.config.lmstudio_internal_port.map(|p| {
                UpstreamTarget::new(UpstreamKind::LmStudio, format!("http://127.0.0.1:{p}"))
            });
            let omlx_target = self
                .config
                .omlx_internal_port
                .map(|p| UpstreamTarget::new(UpstreamKind::Omlx, format!("http://127.0.0.1:{p}")));
            let ollama_fut = probe_with_backoff(&client, &ollama_target, deadline);
            let whisper_fut = probe_with_backoff(&client, &whisper_target, deadline);
            let lmstudio_fut = async {
                match lmstudio_target {
                    Some(t) => probe_with_backoff(&client, &t, deadline).await,
                    None => false,
                }
            };
            let omlx_fut = async {
                match omlx_target {
                    Some(t) => probe_with_backoff(&client, &t, deadline).await,
                    None => false,
                }
            };
            tokio::join!(ollama_fut, whisper_fut, lmstudio_fut, omlx_fut)
        };

        // 4. Bind proxies for ready upstreams; drop listeners for unready ones.
        //    Any error here (after whisper started) must stop whisper so it
        //    isn't orphaned. We use a helper closure to centralize cleanup.
        //    Returns which upstreams actually got a proxy bound.
        let bound_kinds = match self
            .bind_ready_proxies_after_gate(vec![
                GateOutcome {
                    kind: UpstreamKind::Ollama,
                    listener: Some(ollama_listener),
                    ready: ollama_ready,
                    backend: "http://127.0.0.1:11434".to_string(),
                },
                GateOutcome {
                    kind: UpstreamKind::Whisper,
                    listener: Some(whisper_listener),
                    ready: whisper_ready,
                    backend: format!("http://127.0.0.1:{}", self.config.whisper_internal_port),
                },
                GateOutcome {
                    kind: UpstreamKind::LmStudio,
                    listener: lmstudio_listener,
                    ready: lmstudio_ready,
                    backend: self
                        .config
                        .lmstudio_internal_port
                        .map(|p| format!("http://127.0.0.1:{p}"))
                        .unwrap_or_default(),
                },
                GateOutcome {
                    kind: UpstreamKind::Omlx,
                    listener: omlx_listener,
                    ready: omlx_ready,
                    backend: self
                        .config
                        .omlx_internal_port
                        .map(|p| format!("http://127.0.0.1:{p}"))
                        .unwrap_or_default(),
                },
            ])
            .await
        {
            Ok(bound) => bound,
            Err(e) => {
                // Clean up whisper and any proxies already spawned in step 4.
                self.cleanup_partial_start().await;
                return Err(e);
            }
        };

        // 5. Update readiness cache from gate results. `proxy_bound` comes
        //    from the actual binds (step 4), not from probe results — a ready
        //    upstream whose proxy bind was skipped (busy port) must NOT be
        //    reported or advertised as bound.
        {
            let mut r = self.readiness.write().await;
            let now = Instant::now();
            let is_bound = |k: UpstreamKind| bound_kinds.contains(&k);
            if let Some(e) = r.get_mut(&UpstreamKind::Ollama) {
                e.last_probe_ok = ollama_ready;
                e.proxy_bound = is_bound(UpstreamKind::Ollama);
                e.last_probe_at = Some(now);
            }
            if let Some(e) = r.get_mut(&UpstreamKind::Whisper) {
                e.last_probe_ok = whisper_ready;
                e.proxy_bound = is_bound(UpstreamKind::Whisper);
                e.last_probe_at = Some(now);
            }
            if let Some(e) = r.get_mut(&UpstreamKind::LmStudio) {
                e.last_probe_ok = lmstudio_ready;
                e.proxy_bound = is_bound(UpstreamKind::LmStudio);
                e.last_probe_at = Some(now);
            }
            if let Some(e) = r.get_mut(&UpstreamKind::Omlx) {
                e.last_probe_ok = omlx_ready;
                e.proxy_bound = is_bound(UpstreamKind::Omlx);
                e.last_probe_at = Some(now);
            }
            let _ = self.readiness_tx.send(r.clone());
        }

        // 6. Build /info snapshot from the ready subset.
        self.rebuild_info_snapshot().await;

        // 7. mDNS — advertise the ready subset.
        let (mdns_ports, mdns_tailscale) = {
            let info = self.info.read().await;
            (info.ports.clone(), info.tailscale.clone())
        };
        let mdns = match MdnsAdvertiser::start_with_tls(
            &self.config.friendly_name,
            &mdns_ports,
            &self.config.version,
            // Best-effort: if Tailscale isn't up yet, the TXT property is
            // omitted and the watcher's update_ports re-advertise will add
            // it once rebuild_info_snapshot resolves the name.
            mdns_tailscale.as_deref(),
            self.tls_fingerprint(),
        ) {
            Ok(m) => m,
            Err(e) => {
                self.cleanup_partial_start().await;
                return Err(e);
            }
        };
        *self.mdns.lock().await = Some(mdns);

        // 8. Pairing service (always up). Shares the live /info snapshot so
        //    Tailscale discovery sees newly-ready upstreams.
        self.pairing_alive
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let pairing_alive = Arc::clone(&self.pairing_alive);
        let h3 = match spawn_pairing_service(
            self.config.pairing_port,
            #[cfg(test)]
            self.test_listener(self.config.pairing_port),
            self.pairing.clone(),
            self.store.clone(),
            self.info.clone(),
            self.defaults.clone(),
            self.ai_capabilities.clone(),
            pairing_alive,
            self.tls_acceptor.clone(),
        )
        .await
        {
            Ok(h) => h,
            Err(e) => {
                self.cleanup_partial_start().await;
                return Err(e);
            }
        };
        self.handles.lock().await.push(h3);

        // 9. Secondary STT engine idle sweeper. Nothing after this can fail,
        //    so the handle cannot outlive a failed start; `stop()` aborts it.
        self.handles
            .lock()
            .await
            .push(self.stt_engines.spawn_idle_sweeper());

        // Flip running only at the very end (brief lock).
        *self.running.lock().await = true;
        Ok(())
    }

    /// Clean up any partially-started subsystems (mDNS, STT engines, spawned
    /// proxy/pairing tasks, and `proxy_bound` readiness flags) when
    /// `start_with_gate` fails mid-way so failed starts never leak live tasks
    /// or advertisements.
    async fn cleanup_partial_start(&self) {
        if let Some(m) = self.mdns.lock().await.take() {
            m.stop();
        }
        self.stop_stt_engines().await;
        for h in self.handles.lock().await.drain(..) {
            h.abort();
            let _ = h.await;
        }
        let mut r = self.readiness.write().await;
        for state in r.values_mut() {
            state.proxy_bound = false;
        }
        let _ = self.readiness_tx.send(r.clone());
    }

    /// Stop BOTH STT engines — the host's own and a lazily started
    /// secondary — on every teardown path.
    async fn stop_stt_engines(&self) {
        let _ = self.whisper.stop().await;
        self.stt_engines.shutdown().await;
    }

    /// Bind the auth proxies for upstreams that passed the gate, push their
    /// handles, and return the kinds that actually got a proxy bound.
    /// Listeners for unready upstreams (or upstreams without a configured
    /// proxy port, or whose pre-bind was skipped) are dropped so their ports
    /// free up. Centralized so the start() error path can clean up whisper
    /// uniformly.
    async fn bind_ready_proxies_after_gate(
        &self,
        outcomes: Vec<GateOutcome>,
    ) -> Result<Vec<UpstreamKind>, SharingError> {
        let mut handles = self.handles.lock().await;
        let mut bound = Vec::new();
        for outcome in outcomes {
            if !outcome.ready {
                continue; // dropping the listener frees the pre-bound port
            }
            let Some(listener) = outcome.listener else {
                continue;
            };
            let proxy_cfg = match self.proxy_config_for(outcome.kind, &outcome.backend) {
                Some(cfg) => cfg,
                None => continue,
            };
            let h = spawn_auth_proxy_on_listener_with_tls(
                listener,
                proxy_cfg,
                self.store.clone(),
                self.tls_acceptor.clone(),
            )
            .await?;
            handles.push(h);
            bound.push(outcome.kind);
        }
        Ok(bound)
    }

    /// Rebuild the live /info snapshot from the current readiness cache.
    /// Called after the gate and by the ReadinessWatcher whenever the ready
    /// set changes. LM Studio's and oMLX's ports appear only when their
    /// proxies are bound.
    async fn rebuild_info_snapshot(&self) {
        let (lmstudio_port, omlx_port) = {
            let r = self.readiness.read().await;
            let bound = |kind: UpstreamKind| r.get(&kind).map(|s| s.proxy_bound).unwrap_or(false);
            let lmstudio_port = if bound(UpstreamKind::LmStudio) {
                self.config.lmstudio_proxy_port
            } else {
                None
            };
            let omlx_port = if bound(UpstreamKind::Omlx) {
                self.config.omlx_proxy_port
            } else {
                None
            };
            (lmstudio_port, omlx_port)
        };

        let needs_tailscale = {
            let mut info = self.info.write().await;
            info.ports.lmstudio = lmstudio_port;
            info.ports.omlx = omlx_port;
            info.tailscale.is_none()
        };

        // One-shot Tailscale DNS discovery: run AFTER dropping `readiness` and
        // `info` locks so `/info`, `status()`, and `stop()` are never blocked
        // while the Tailscale CLI runs. Also race against `watcher_stop` so a
        // concurrent `stop()` cancels an in-flight probe immediately.
        if needs_tailscale {
            let mut cancel = self.watcher_stop.subscribe();
            if *cancel.borrow() {
                return;
            }
            let result = tokio::select! {
                biased;
                _ = cancel.changed() => return,
                res = crate::tailscale::self_dns_name() => res,
            };
            if let Some(ref name) = result {
                tracing::info!(tailscale = %name, "sharing: discovered Tailscale DNS name");
                let mut info = self.info.write().await;
                if info.tailscale.is_none() {
                    info.tailscale = result;
                }
            }
        }
    }

    /// Spawn the long-lived ReadinessWatcher. Probes every 10s; on a change
    /// in the ready set, binds newly-ready upstreams, re-advertises mDNS,
    /// updates /info, and pushes the new ReadinessState on the watch channel.
    /// The task notices `running` flip to false on its next tick and exits.
    /// Aborted indirectly by `stop()` (which sets running=false).
    pub fn spawn_readiness_watcher(self: &Arc<Self>, http_client: reqwest::Client) {
        let mut slot = self.watcher.lock().expect("watcher lock");
        if slot.is_some() {
            return;
        }
        self.watcher_stop.send_replace(false);
        let mut cancel = self.watcher_stop.subscribe();
        // WEAK on purpose: a watcher that held its service strongly would
        // keep that service alive for exactly as long as the service's own
        // Drop is supposed to end it — the Drop could never run.
        let svc = Arc::downgrade(self);
        *slot = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.changed() => break,
                    _ = interval.tick() => {}
                }
                // The service is borrowed for ONE pass and released before
                // the next wait, so its owner can drop it between passes —
                // and then there is nothing left to watch.
                let Some(svc) = svc.upgrade() else {
                    break;
                };
                if !*svc.running.lock().await {
                    break;
                }
                svc.bind_ready_upstreams_once(&http_client).await;
                if *cancel.borrow() {
                    break;
                }
            }
        }));
    }

    /// One pass of the watcher: probe every configured upstream that isn't
    /// already bound, bind proxies for newly-ready ones, rebuild /info,
    /// re-advertise mDNS, and push the new ReadinessState. Also refreshes
    /// `last_probe_ok` for already-bound upstreams so `status()` stays honest.
    ///
    /// Called by the watcher loop (every 10s) and by tests. Does NOT unbind
    /// proxies for upstreams that later fail (per the chosen "gate then
    /// self-heal, no per-request retry" design) — a bound upstream that fails
    /// keeps its proxy and 502s; `status()` reports `last_probe_ok=false`.
    pub async fn bind_ready_upstreams_once(&self, client: &reqwest::Client) {
        let _pass = self.watcher_pass.lock().await;
        if !*self.running.lock().await {
            return;
        }
        let targets: Vec<(UpstreamKind, UpstreamTarget)> = {
            let r = self.readiness.read().await;
            self.unbound_probe_targets(&r)
        };
        let mut changed = false;
        for (kind, target) in targets {
            let ready = probe_ready(client, &target).await;
            if !ready {
                continue;
            }
            let proxy_cfg = match self.proxy_config_for(kind, &target.base_url) {
                Some(cfg) => cfg,
                None => continue,
            };
            #[cfg(test)]
            {
                let pause = { self.before_watcher_bind.lock().unwrap().clone() };
                if let Some((entered, release)) = pause {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            // Publish the listener while holding the running gate. Stop either
            // wins first, or drains this listener after publication.
            let running = self.running.lock().await;
            if !*running {
                return;
            }
            match self.spawn_proxy(proxy_cfg).await {
                Ok(h) => {
                    self.handles.lock().await.push(h);
                    let mut r = self.readiness.write().await;
                    if let Some(e) = r.get_mut(&kind) {
                        e.proxy_bound = true;
                        e.last_probe_ok = true;
                        e.last_probe_at = Some(Instant::now());
                        tracing::info!(upstream = ?kind, "watcher: upstream became ready, proxy bound");
                    }
                    changed = true;
                }
                Err(e) => {
                    tracing::warn!(upstream = ?kind, error = %e, "watcher: failed to bind proxy for ready upstream");
                }
            }
        }

        if changed {
            self.rebuild_info_snapshot().await;
            // Re-advertise mDNS with the new ports. The advertiser is taken
            // out of the slot across the snapshot read — if `stop()` runs in
            // that window it sees an empty slot and skips `m.stop()`, so the
            // reinsert below must not resurrect a dead service. Holding the
            // `running` lock across the decision closes the race: `stop()`
            // takes `running` before touching `mdns`, so either it already
            // flipped `running` to false (we stop the advertiser) or it
            // can't complete until after our reinsert (and will then stop
            // what it finds in the slot).
            let advertiser = { self.mdns.lock().await.take() };
            if let Some(m) = advertiser {
                let snapshot = self.info.read().await;
                let ports = snapshot.ports.clone();
                let ts = snapshot.tailscale.clone();
                drop(snapshot);
                let running = self.running.lock().await;
                if *running {
                    *self.mdns.lock().await = Some(m.update_ports(&ports, ts.as_deref()));
                } else {
                    m.stop();
                }
                drop(running);
            }
            let r = self.readiness.read().await.clone();
            let _ = self.readiness_tx.send(r);
        } else {
            self.refresh_probe_health(client).await;
        }
    }

    /// Build the list of (kind, target) pairs for configured-but-unbound
    /// upstreams. Read-only; borrows the readiness cache.
    fn unbound_probe_targets(&self, r: &ReadinessState) -> Vec<(UpstreamKind, UpstreamTarget)> {
        let mut v = Vec::new();
        for kind in [
            UpstreamKind::Ollama,
            UpstreamKind::Whisper,
            UpstreamKind::LmStudio,
            UpstreamKind::Omlx,
        ] {
            let st = *r.get(&kind).unwrap_or(&ProbeState::default());
            if !st.configured || st.proxy_bound {
                continue;
            }
            let base = match kind {
                UpstreamKind::Ollama => "http://127.0.0.1:11434".to_string(),
                UpstreamKind::Whisper => {
                    format!("http://127.0.0.1:{}", self.config.whisper_internal_port)
                }
                UpstreamKind::LmStudio => match self.config.lmstudio_internal_port {
                    Some(p) => format!("http://127.0.0.1:{p}"),
                    None => continue,
                },
                UpstreamKind::Omlx => match self.config.omlx_internal_port {
                    Some(p) => format!("http://127.0.0.1:{p}"),
                    None => continue,
                },
            };
            v.push((kind, UpstreamTarget::new(kind, base)));
        }
        v
    }

    /// Build the ProxyConfig for binding a given upstream's auth proxy, or
    /// None if the upstream isn't configured (e.g. LM Studio has no ports).
    fn proxy_config_for(&self, kind: UpstreamKind, backend_url: &str) -> Option<ProxyConfig> {
        let proxy_port = match kind {
            UpstreamKind::Ollama => self.config.ollama_proxy_port,
            UpstreamKind::Whisper => self.config.whisper_proxy_port,
            UpstreamKind::LmStudio => self.config.lmstudio_proxy_port?,
            UpstreamKind::Omlx => self.config.omlx_proxy_port?,
        };
        let inject_api_key = match kind {
            UpstreamKind::Whisper => Some(self.config.whisper_internal_api_key.clone()),
            _ => None,
        };
        // whisper-server has no `GET /v1/models`; give paired clients'
        // strict Test Connection a truthful listing instead of a 404.
        let synthetic_models = match kind {
            UpstreamKind::Whisper => {
                Some(vec![whisper_model_label(&self.config.whisper_model_path)])
            }
            _ => None,
        };
        // Per-proxy bounded concurrency: oMLX supports native continuous
        // batching (4), Ollama/LM Studio tolerate modest parallelism (2), and
        // the shared Whisper/Cohere STT proxy serializes audio inference (1)
        // so concurrent transcriptions do not thrash host CPU/GPU/RAM.
        let max_concurrent = match kind {
            UpstreamKind::Omlx => Some(4),
            UpstreamKind::Ollama | UpstreamKind::LmStudio => Some(2),
            UpstreamKind::Whisper => Some(1),
        };
        Some(ProxyConfig {
            listen_port: proxy_port,
            backend_url: backend_url.to_string(),
            path_prefix: "/".to_string(),
            inject_api_key,
            synthetic_models,
            stt_engine: (kind == UpstreamKind::Whisper).then(|| self.stt_engine().to_string()),
            stt_router: (kind == UpstreamKind::Whisper)
                .then(|| self.stt_engines.clone() as Arc<dyn SttRouter>),
            max_concurrent,
            max_queue_depth: Some(crate::auth_proxy::DEFAULT_MAX_QUEUE_DEPTH),
        })
    }

    /// Refresh `last_probe_ok` for already-bound upstreams (status honesty).
    /// Does not bind or unbind anything.
    async fn refresh_probe_health(&self, client: &reqwest::Client) {
        let kinds: Vec<(UpstreamKind, String)> = {
            let r = self.readiness.read().await;
            self.bound_probe_targets(&r)
        };
        let mut changed = false;
        let now = Instant::now();
        for (kind, base) in kinds {
            let target = UpstreamTarget::new(kind, base);
            let ok = probe_ready(client, &target).await;
            let mut r = self.readiness.write().await;
            if let Some(e) = r.get_mut(&kind) {
                if e.last_probe_ok != ok {
                    changed = true;
                }
                e.last_probe_ok = ok;
                e.last_probe_at = Some(now);
            }
        }
        if changed {
            let r = self.readiness.read().await.clone();
            let _ = self.readiness_tx.send(r);
        }
    }

    /// Build the list of (kind, base_url) pairs for bound upstreams, for
    /// periodic health probing. Read-only; borrows the readiness cache.
    fn bound_probe_targets(&self, r: &ReadinessState) -> Vec<(UpstreamKind, String)> {
        let mut v = Vec::new();
        for kind in [
            UpstreamKind::Ollama,
            UpstreamKind::Whisper,
            UpstreamKind::LmStudio,
            UpstreamKind::Omlx,
        ] {
            let st = *r.get(&kind).unwrap_or(&ProbeState::default());
            if !st.configured || !st.proxy_bound {
                continue;
            }
            let base = match kind {
                UpstreamKind::Ollama => "http://127.0.0.1:11434".to_string(),
                UpstreamKind::Whisper => {
                    format!("http://127.0.0.1:{}", self.config.whisper_internal_port)
                }
                UpstreamKind::LmStudio => match self.config.lmstudio_internal_port {
                    Some(p) => format!("http://127.0.0.1:{p}"),
                    None => continue,
                },
                UpstreamKind::Omlx => match self.config.omlx_internal_port {
                    Some(p) => format!("http://127.0.0.1:{p}"),
                    None => continue,
                },
            };
            v.push((kind, base));
        }
        v
    }

    /// The advertisement gate is deliberately short. A live model switch has
    /// its own bounded initialization deadline and observes actual child exits.
    pub async fn wait_for_stt_ready(
        &self,
        timeout: std::time::Duration,
    ) -> Result<(), SharingError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_millis(100))
            .timeout(timeout.min(std::time::Duration::from_millis(250)))
            .build()
            .map_err(|_| {
                SharingError::WhisperSupervisor("Cannot build STT readiness probe".into())
            })?;
        let target = UpstreamTarget::new(
            UpstreamKind::Whisper,
            format!("http://127.0.0.1:{}", self.config.whisper_internal_port),
        );
        loop {
            if self.whisper.startup_child_exited() {
                return Err(SharingError::WhisperSupervisor(
                    "STT child exited during model initialization".into(),
                ));
            }
            if !*self.running.lock().await {
                return Err(SharingError::WhisperSupervisor(
                    "STT startup cancelled".into(),
                ));
            }
            if probe_ready(&client, &target).await {
                if self.whisper.startup_child_exited() {
                    continue;
                }
                self.bind_ready_upstreams_once(&client).await;
                if self
                    .readiness
                    .read()
                    .await
                    .get(&UpstreamKind::Whisper)
                    .is_some_and(|p| p.proxy_bound && p.last_probe_ok)
                {
                    return Ok(());
                }
                return Err(SharingError::WhisperSupervisor(
                    "STT proxy could not bind after model initialization".into(),
                ));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(SharingError::WhisperSupervisor(
                    "STT model initialization timed out".into(),
                ));
            }
            tokio::time::sleep(remaining.min(std::time::Duration::from_millis(50))).await;
        }
    }

    /// Stop all sharing subsystems.
    ///
    /// Unregisters mDNS, kills the whisper-server child, and aborts all
    /// proxy/pairing join handles. The ReadinessWatcher notices `running`
    /// flipped to false on its next tick and exits. Idempotent: calling
    /// `stop()` when already stopped is a no-op.
    pub async fn stop(&self) -> Result<(), SharingError> {
        // Take both guards so a concurrent start() (holding `starting`) can't
        // flip `running` back on between our check and the teardown. Also
        // clear `starting` so a stuck/abandoned start is recoverable.
        let mut running = self.running.lock().await;
        let was_running = *running;
        *running = false;
        drop(running);
        self.watcher_stop.send_replace(true);
        let watcher = { self.watcher.lock().expect("watcher lock").take() };
        if let Some(watcher) = watcher {
            let _ = watcher.await;
        }
        let _pass = self.watcher_pass.lock().await;
        *self.starting.lock().await = false;
        if !was_running {
            // Even if not fully running, a half-started service may have
            // spawned the whisper child; clean it up defensively.
            if let Some(m) = self.mdns.lock().await.take() {
                m.stop();
            }
            self.stop_stt_engines().await;
            for h in self.handles.lock().await.drain(..) {
                h.abort();
                let _ = h.await;
            }
            return Ok(());
        }
        if let Some(m) = self.mdns.lock().await.take() {
            m.stop();
        }
        self.stop_stt_engines().await;
        self.ai_capabilities.clear_cache().await;
        for h in self.handles.lock().await.drain(..) {
            h.abort();
            let _ = h.await;
        }
        Ok(())
    }

    /// Snapshot the current health of all subsystems.
    ///
    /// Returns immediately without blocking on any subsystem. The
    /// `paired_clients` count is read from the token store synchronously.
    pub async fn status(&self) -> SharingStatus {
        let running = *self.running.lock().await;
        let n = self.store.list().map(|v| v.len() as u32).unwrap_or(0);
        let r = self.readiness.read().await;
        let get = |k: UpstreamKind| -> ProbeState { *r.get(&k).unwrap_or(&ProbeState::default()) };
        let ollama = get(UpstreamKind::Ollama);
        let whisper = get(UpstreamKind::Whisper);
        let lmstudio = get(UpstreamKind::LmStudio);
        let omlx = get(UpstreamKind::Omlx);
        SharingStatus {
            enabled: running,
            ollama_ok: running && ollama.proxy_bound && ollama.last_probe_ok,
            whisper_ok: running && whisper.proxy_bound && whisper.last_probe_ok,
            stt_engine: self.stt_engine().into(),
            stt_model: whisper_model_label(&self.config.whisper_model_path),
            lmstudio_ok: running
                && lmstudio.configured
                && lmstudio.proxy_bound
                && lmstudio.last_probe_ok,
            omlx_ok: running && omlx.configured && omlx.proxy_bound && omlx.last_probe_ok,
            // Honest bits: an advertiser actually in the slot, a pairing
            // server whose serve loop is still running — not plain mirrors
            // of `running` that reported dead subsystems as healthy.
            mdns_ok: running && self.mdns.lock().await.is_some(),
            pairing_ok: running
                && self
                    .pairing_alive
                    .load(std::sync::atomic::Ordering::Relaxed),
            paired_clients: n,
        }
    }
}

impl Drop for SharingService {
    fn drop(&mut self) {
        // An owner that never reached `stop()`: nothing it started may
        // outlive it. Synchronous by necessity — the async teardown is
        // `stop()`, which every deliberate path still uses.
        if let Ok(mut handles) = self.handles.try_lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
        if let Ok(mut mdns) = self.mdns.try_lock()
            && let Some(mdns) = mdns.take()
        {
            mdns.stop();
        }
        self.watcher_stop.send_replace(true);
        if let Ok(mut watcher) = self.watcher.try_lock()
            && let Some(watcher) = watcher.take()
        {
            watcher.abort();
        }
        self.whisper.abort_supervision();
        self.stt_engines.abort_secondary();
    }
}

/// Public, unauthenticated snapshot of an office server's identity and
/// service ports. Returned by GET /info on the pairing port so clients
/// that can't see the server's mDNS broadcasts (e.g. across Tailscale)
/// can probe for FerriScribe servers without exchanging secrets.
#[derive(Clone, Serialize)]
pub struct InfoSnapshot {
    pub host: String,
    pub version: String,
    pub ports: crate::mdns::ServerPorts,
    /// This machine's Tailscale DNS name (e.g. `clinic.tail-abc.ts.net`),
    /// discovered by shelling out to `tailscale status --json`. `None` when
    /// Tailscale is absent or not authenticated. Published so clients that
    /// pair over LAN (mDNS) or probe `/info` learn the Tailscale address
    /// they need for content sync (which is Tailscale-only for PHI).
    /// Skipped from the JSON when `None` for backward compatibility with
    /// older clients whose wire type lacks the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<String>,
    /// Pinned TLS certificate fingerprint (`sha256:<64-lowercase-hex>`) when
    /// the Office Server serves HTTPS. Omitted when running without TLS so
    /// older clients and plaintext fixtures remain backward-compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

/// Build the pairing HTTP service's router: `/pair/enroll`, the loopback-only
/// `/pair/clients` + `/pair/revoke/{id}` admin routes, the public `/info`
/// snapshot, and the bearer-gated `/ports` and `/v1/ai/capabilities` routes.
///
/// `defaults` is the live [`ServerDefaults`] cell read by `/pair/enroll`, so
/// a [`SharingService::set_default_ai`] on the running service is served to
/// the next enrolling client. Public for the crate's end-to-end test, which
/// serves the production router on an ephemeral loopback port.
pub fn build_pairing_router(
    pairing: Arc<PairingState>,
    store: Arc<TokenStore>,
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
) -> axum::Router {
    let ai_capabilities = Arc::new(AiCapabilitiesService::new(
        Arc::new(tokio::sync::RwLock::new(ReadinessState::new())),
        defaults.clone(),
        AiUpstreamEndpoints::default(),
    ));
    build_pairing_router_with_capabilities(pairing, store, info, defaults, ai_capabilities)
}

/// Build the pairing HTTP service's router with an explicit
/// [`AiCapabilitiesService`] backed by live readiness and upstream loopback
/// ports.
pub fn build_pairing_router_with_capabilities(
    pairing: Arc<PairingState>,
    store: Arc<TokenStore>,
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    ai_capabilities: Arc<AiCapabilitiesService>,
) -> axum::Router {
    build_pairing_router_inner(
        pairing,
        store,
        info,
        defaults,
        ai_capabilities,
        Arc::new(tokio::sync::Semaphore::new(8)),
    )
}

fn build_pairing_router_inner(
    pairing: Arc<PairingState>,
    store: Arc<TokenStore>,
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    ai_capabilities: Arc<AiCapabilitiesService>,
    validators: Arc<tokio::sync::Semaphore>,
) -> axum::Router {
    use axum::{
        Json, Router,
        extract::{ConnectInfo, State},
        http::{HeaderMap, HeaderValue, StatusCode},
        response::{IntoResponse, Response},
        routing::{get, post},
    };
    use serde::{Deserialize, Serialize};
    use std::net::SocketAddr;

    #[derive(Clone)]
    struct St {
        pairing: Arc<PairingState>,
        store: Arc<TokenStore>,
        info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
        defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
        ai_capabilities: Arc<AiCapabilitiesService>,
        fail_limiter: Arc<medical_security::rate_limiter::AuthAdmissionGuard>,
        validators: Arc<tokio::sync::Semaphore>,
    }

    enum PairingAuthError {
        MissingBearer,
        UnknownToken,
        RateLimited,
        Internal,
    }

    impl IntoResponse for PairingAuthError {
        fn into_response(self) -> Response {
            let (status, reason) = match self {
                Self::MissingBearer => (StatusCode::UNAUTHORIZED, Some("missing-bearer")),
                Self::UnknownToken => (StatusCode::UNAUTHORIZED, Some("unknown-token")),
                Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, Some("rate-limited")),
                Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, None),
            };
            let mut resp = (status, "").into_response();
            if let Some(reason) = reason {
                resp.headers_mut()
                    .insert("x-auth-reason", HeaderValue::from_static(reason));
            }
            resp
        }
    }

    fn extract_pairing_bearer(headers: &HeaderMap) -> Option<&str> {
        let raw = headers
            .get(axum::http::header::AUTHORIZATION)?
            .to_str()
            .ok()?;
        // RFC 7235: auth-scheme is case-insensitive (`Bearer`, `bearer`, `BEARER`).
        let (scheme, token) = raw.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        if token.is_empty()
            || !token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-._~+/=".contains(&c))
        {
            return None;
        }
        Some(token)
    }

    fn consume_failure_budget(
        st: &St,
        token: Option<&str>,
        fallback: PairingAuthError,
    ) -> PairingAuthError {
        if st.fail_limiter.record_failure(token) {
            if let Some(total) = st.fail_limiter.note_throttled() {
                tracing::warn!(
                    status = 429,
                    reason = "rate-limited",
                    throttled_total = total,
                    "pairing: failed-auth budget exhausted"
                );
            }
            PairingAuthError::RateLimited
        } else {
            fallback
        }
    }

    /// Shared bearer gate for authenticated control-port endpoints
    /// (`GET /ports`, `GET /v1/info`, `GET /v1/ai/capabilities`).
    async fn validate_pairing_bearer(
        st: &St,
        headers: &HeaderMap,
    ) -> Result<i64, PairingAuthError> {
        let Some(bearer) = extract_pairing_bearer(headers) else {
            let err = consume_failure_budget(st, None, PairingAuthError::MissingBearer);
            if matches!(err, PairingAuthError::MissingBearer) {
                tracing::warn!(
                    status = 401,
                    reason = "missing-bearer",
                    "pairing: missing or malformed bearer"
                );
            }
            return Err(err);
        };

        // Pre-validation admission control: once the failure bucket is exhausted,
        // reject unknown/revoked bearer attempts with 429 BEFORE acquiring a
        // validator permit or touching TokenStore's SQLite mutex. Active issued
        // tokens hit the in-memory hash mirror and proceed to live validation.
        if !st.store.has_active_token_hash(bearer) && !st.fail_limiter.admit_before_validate(bearer)
        {
            if let Some(total) = st.fail_limiter.note_throttled() {
                tracing::warn!(
                    status = 429,
                    reason = "rate-limited",
                    throttled_total = total,
                    "pairing: failed-auth budget exhausted before validation"
                );
            }
            return Err(PairingAuthError::RateLimited);
        }

        let token = bearer.to_string();
        let permit = st
            .validators
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| PairingAuthError::Internal)?;
        let store = st.store.clone();
        let valid = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match store.validate(&token) {
                Ok(Some(row)) => {
                    let _ = store.touch(row.id);
                    Ok(Some(row.id))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await
        .map_err(|_| PairingAuthError::Internal)?;

        match valid {
            Ok(Some(client_id)) => {
                st.fail_limiter.record_valid(bearer);
                tracing::debug!(client_id, "pairing: validated bearer");
                Ok(client_id)
            }
            Ok(None) => {
                let err = consume_failure_budget(st, Some(bearer), PairingAuthError::UnknownToken);
                if matches!(err, PairingAuthError::UnknownToken) {
                    tracing::warn!(
                        status = 401,
                        reason = "unknown-token",
                        "pairing: unknown or revoked bearer"
                    );
                }
                Err(err)
            }
            Err(_) => {
                tracing::warn!(status = 500, "pairing: token store validation error");
                Err(PairingAuthError::Internal)
            }
        }
    }

    #[derive(Deserialize)]
    struct EnrollReq {
        code: String,
        label: String,
    }
    /// The token plus the server's advertised clinical LLM (omitted when the
    /// server has none configured — see [`ServerDefaults`]).
    #[derive(Serialize)]
    struct EnrollResp {
        token: String,
        #[serde(flatten)]
        defaults: ServerDefaults,
    }

    async fn enroll(
        State(st): State<St>,
        Json(req): Json<EnrollReq>,
    ) -> Result<Json<EnrollResp>, StatusCode> {
        let trimmed = req.label.trim();
        if trimmed.is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let truncated: String = trimmed
            .chars()
            .take(crate::token_store::TokenStore::MAX_CLIENT_LABEL_CHARS)
            .collect();
        let token = st
            .pairing
            .enroll(&req.code, &truncated)
            .await
            .map_err(|e| match e {
                crate::pairing::PairingError::EmptyLabel => StatusCode::BAD_REQUEST,
                crate::pairing::PairingError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::UNAUTHORIZED,
            })?;
        let defaults = st.defaults.read().await.clone();
        Ok(Json(EnrollResp { token, defaults }))
    }

    #[derive(Serialize)]
    struct ClientView {
        id: i64,
        label: String,
    }

    /// Admin endpoint: list paired clients. Loopback-only.
    async fn list_clients(
        State(st): State<St>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
    ) -> Result<Json<Vec<ClientView>>, StatusCode> {
        if !addr.ip().is_loopback() {
            return Err(StatusCode::FORBIDDEN);
        }
        let v = st
            .store
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|r| ClientView {
                id: r.id,
                label: r.label,
            })
            .collect();
        Ok(Json(v))
    }

    /// Admin endpoint: revoke a client. Loopback-only.
    async fn revoke(
        State(st): State<St>,
        ConnectInfo(addr): ConnectInfo<SocketAddr>,
        axum::extract::Path(id): axum::extract::Path<i64>,
    ) -> StatusCode {
        if !addr.ip().is_loopback() {
            return StatusCode::FORBIDDEN;
        }
        match st.store.revoke(id) {
            Ok(_) => StatusCode::NO_CONTENT,
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Public discovery: serves the live /info snapshot so Tailscale clients
    /// polling it see newly-ready upstreams (e.g. LM Studio) without a
    /// Stop+Start. Same shape mDNS broadcasts. No secrets, no codes, no AI
    /// capabilities.
    async fn info_handler(State(st): State<St>) -> Json<InfoSnapshot> {
        Json(st.info.read().await.clone())
    }

    async fn ports_handler(
        State(st): State<St>,
        headers: HeaderMap,
    ) -> Result<Json<ServerPorts>, PairingAuthError> {
        let _client_id = validate_pairing_bearer(&st, &headers).await?;
        Ok(Json(st.info.read().await.ports.clone()))
    }

    async fn authenticated_info_handler(
        State(st): State<St>,
        headers: HeaderMap,
    ) -> Result<Json<InfoSnapshot>, PairingAuthError> {
        let _client_id = validate_pairing_bearer(&st, &headers).await?;
        Ok(Json(st.info.read().await.clone()))
    }

    async fn ai_capabilities_handler(
        State(st): State<St>,
        headers: HeaderMap,
    ) -> Result<Json<AiCapabilities>, PairingAuthError> {
        let client_id = validate_pairing_bearer(&st, &headers).await?;
        let caps = st.ai_capabilities.snapshot().await;
        tracing::debug!(
            client_id,
            providers = caps.providers.len(),
            ocr_available = caps.ocr.available,
            "pairing: serving AI capabilities"
        );
        Ok(Json(caps))
    }

    let st = St {
        pairing,
        store,
        info,
        defaults,
        ai_capabilities,
        fail_limiter: Arc::new(medical_security::rate_limiter::AuthAdmissionGuard::new(30)),
        validators,
    };
    Router::new()
        .route("/pair/enroll", post(enroll))
        .route("/pair/clients", get(list_clients))
        .route("/pair/revoke/{id}", post(revoke))
        .route("/info", get(info_handler))
        .route("/v1/info", get(authenticated_info_handler))
        .route("/ports", get(ports_handler))
        .route("/v1/ai/capabilities", get(ai_capabilities_handler))
        .with_state(st)
}

#[allow(clippy::too_many_arguments)]
async fn spawn_pairing_service(
    port: u16,
    #[cfg(test)] reserved: crate::Result<Option<tokio::net::TcpListener>>,
    pairing: Arc<PairingState>,
    store: Arc<TokenStore>,
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    ai_capabilities: Arc<AiCapabilitiesService>,
    alive: Arc<std::sync::atomic::AtomicBool>,
    tls: Option<TlsAcceptor>,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    use std::net::SocketAddr;

    let app =
        build_pairing_router_with_capabilities(pairing, store, info, defaults, ai_capabilities);
    #[cfg(test)]
    let reserved = reserved?;
    #[cfg(not(test))]
    let reserved: Option<tokio::net::TcpListener> = None;
    let listener = match reserved {
        Some(listener) => listener,
        None => tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .map_err(|e| crate::SharingError::Pairing(format!("bind 0.0.0.0:{port}: {e}")))?,
    };

    match tls {
        Some(acceptor) => {
            use axum::serve::ListenerExt as _;
            let tls_listener = TlsListener::new(listener, acceptor)
                .map_err(|e| crate::SharingError::Pairing(format!("tls listener: {e}")))?
                // Axum's blanket `Connected<IncomingStream<TapIo<L, F>>> for L::Addr`
                // enables `into_make_service_with_connect_info::<SocketAddr>()` on
                // custom `Listener` types without hitting orphan-rule limits.
                .tap_io(|_| {});
            Ok(tokio::spawn(async move {
                alive.store(true, std::sync::atomic::Ordering::Relaxed);
                let serve = axum::serve(
                    tls_listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await;
                let _ = serve;
                alive.store(false, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!("pairing TLS server exited; pairing_ok will report false");
            }))
        }
        None => Ok(tokio::spawn(async move {
            alive.store(true, std::sync::atomic::Ordering::Relaxed);
            let serve = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
            // Serve loop ended (crash or task abort) — surface that honestly.
            let _ = serve;
            alive.store(false, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!("pairing HTTP server exited; pairing_ok will report false");
        })),
    }
}

#[cfg(test)]
mod pairing_router_tests {
    use super::*;
    use crate::mdns::ServerPorts;
    use crate::pairing::PairingState;
    use crate::token_store::TokenStore;
    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tempfile::tempdir;
    use tower::ServiceExt;

    fn fresh_store_and_pairing() -> (tempfile::TempDir, Arc<TokenStore>, Arc<PairingState>) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.db");
        let key = [0u8; 32];
        let store = Arc::new(TokenStore::open(&path, &key).expect("open store"));
        let pairing = Arc::new(PairingState::new(store.clone()));
        (dir, store, pairing)
    }

    fn sample_info() -> InfoSnapshot {
        InfoSnapshot {
            host: "test-host".into(),
            version: "9.9.9".into(),
            ports: ServerPorts {
                ollama: Some(11435),
                whisper: Some(8081),
                lmstudio: None,
                omlx: None,
                pairing: Some(11436),
                vocab: Some(11437),
            },
            tailscale: None,
            tls_fingerprint: None,
        }
    }

    fn loopback_connect_info() -> ConnectInfo<SocketAddr> {
        ConnectInfo("127.0.0.1:50000".parse().unwrap())
    }

    fn lan_connect_info() -> ConnectInfo<SocketAddr> {
        ConnectInfo("192.168.1.50:50000".parse().unwrap())
    }

    fn json_body<T: serde::Serialize>(v: &T) -> Body {
        Body::from(serde_json::to_vec(v).unwrap())
    }

    #[tokio::test]
    async fn enroll_succeeds_with_valid_code() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let app = build_pairing_router(
            pairing.clone(),
            store.clone(),
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::POST)
            .uri("/pair/enroll")
            .header("content-type", "application/json")
            .body(json_body(
                &serde_json::json!({ "code": code, "label": "iPad" }),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(parsed["token"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn enroll_returns_401_on_invalid_code() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let app = build_pairing_router(
            pairing,
            store.clone(),
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::POST)
            .uri("/pair/enroll")
            .header("content-type", "application/json")
            .body(json_body(
                &serde_json::json!({ "code": "000000", "label": "iPad" }),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn enroll_persists_token_in_store() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let app = build_pairing_router(
            pairing.clone(),
            store.clone(),
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::POST)
            .uri("/pair/enroll")
            .header("content-type", "application/json")
            .body(json_body(
                &serde_json::json!({ "code": code, "label": "phone-1" }),
            ))
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "phone-1");
    }

    fn omlx_defaults() -> ServerDefaults {
        ServerDefaults {
            default_ai_provider: Some("omlx".into()),
            default_ai_model: Some("Qwen4-35B-A3B-oQ4e-mtp".into()),
            default_ocr_model: None,
            default_translation_model: None,
        }
    }

    /// A router with nothing advertised — the pre-defaults server shape.
    fn sample_defaults() -> Arc<tokio::sync::RwLock<ServerDefaults>> {
        Arc::new(tokio::sync::RwLock::new(ServerDefaults::default()))
    }

    async fn post_enroll(app: &axum::Router, pairing: &PairingState) -> serde_json::Value {
        let code = pairing.issue_code().await;
        let req = Request::builder()
            .method(Method::POST)
            .uri("/pair/enroll")
            .header("content-type", "application/json")
            .body(json_body(
                &serde_json::json!({ "code": code, "label": "room-6" }),
            ))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// `/pair/enroll` advertises the office server's own clinical LLM so a
    /// freshly paired client adopts it instead of the alphabetically-first
    /// model id (on a server hosting an OCR model, that first id is the OCR
    /// model). The router reads a live cell: a host that changes provider
    /// or model while sharing keeps running advertises the new choice to
    /// the next client with no restart.
    #[tokio::test]
    async fn enroll_advertises_the_default_ai_and_follows_refreshes() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let defaults = Arc::new(tokio::sync::RwLock::new(omlx_defaults()));
        let app = build_pairing_router(
            pairing.clone(),
            store,
            Arc::new(tokio::sync::RwLock::new(sample_info())),
            defaults.clone(),
        );

        let body = post_enroll(&app, &pairing).await;
        assert!(body["token"].as_str().is_some_and(|s| !s.is_empty()));
        assert_eq!(body["default_ai_provider"], "omlx");
        assert_eq!(body["default_ai_model"], "Qwen4-35B-A3B-oQ4e-mtp");

        *defaults.write().await = ServerDefaults {
            default_ai_provider: Some("ollama".into()),
            default_ai_model: Some("llama3".into()),
            default_ocr_model: Some("glm-ocr".into()),
            default_translation_model: Some("gemma3:4b".into()),
        };
        let body = post_enroll(&app, &pairing).await;
        assert_eq!(body["default_ai_provider"], "ollama");
        assert_eq!(body["default_ai_model"], "llama3");
        assert_eq!(body["default_ocr_model"], "glm-ocr");
        assert_eq!(body["default_translation_model"], "gemma3:4b");
    }

    /// A server with nothing configured omits the fields entirely, so the
    /// response stays the token-only shape older clients were built against
    /// (and those clients ignore unknown keys anyway).
    #[tokio::test]
    async fn enroll_omits_unset_defaults() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let app = build_pairing_router(
            pairing.clone(),
            store,
            Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let body = post_enroll(&app, &pairing).await;
        let keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["token"], "token only: {body}");
    }

    /// A new client reading an OLDER server's token-only response sees
    /// "nothing advertised" instead of a failed pair.
    #[test]
    fn server_defaults_default_when_an_older_server_omits_them() {
        let defaults: ServerDefaults = serde_json::from_str(r#"{"token":"abc"}"#).unwrap();
        assert_eq!(defaults, ServerDefaults::default());
        let json = serde_json::to_value(ServerDefaults::default()).unwrap();
        assert!(json.as_object().unwrap().is_empty());
    }

    /// `SharingService::new` seeds the advertisement from its config (the
    /// Tauri layer builds that config from the host's AppConfig).
    #[tokio::test]
    async fn service_seeds_default_ai_from_config_and_replaces_it_on_set() {
        let dir = tempdir().unwrap();
        let config = SharingConfig {
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [7u8; 32],
            defaults: omlx_defaults(),
            ..Default::default()
        };
        let svc = SharingService::new(config).unwrap();
        assert_eq!(svc.default_ai().await, omlx_defaults());

        svc.set_default_ai(ServerDefaults::default()).await;
        assert_eq!(svc.default_ai().await, ServerDefaults::default());
    }

    #[tokio::test]
    async fn list_clients_from_loopback_returns_paired_clients() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let _ = pairing.enroll(&code, "loopback-client").await.unwrap();
        let app = build_pairing_router(
            pairing,
            store,
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::GET)
            .uri("/pair/clients")
            .extension(loopback_connect_info())
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["label"], "loopback-client");
    }

    #[tokio::test]
    async fn list_clients_from_non_loopback_returns_403() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let _ = pairing.enroll(&code, "client").await.unwrap();
        let app = build_pairing_router(
            pairing,
            store,
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::GET)
            .uri("/pair/clients")
            .extension(lan_connect_info())
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn revoke_from_loopback_removes_token() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let _ = pairing.enroll(&code, "to-revoke").await.unwrap();
        let id = store.list().unwrap()[0].id;
        let app = build_pairing_router(
            pairing,
            store.clone(),
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/pair/revoke/{id}"))
            .extension(loopback_connect_info())
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(store.list().unwrap().is_empty());
    }

    #[tokio::test]
    async fn revoke_from_non_loopback_returns_403() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let _ = pairing.enroll(&code, "to-keep").await.unwrap();
        let id = store.list().unwrap()[0].id;
        let app = build_pairing_router(
            pairing,
            store.clone(),
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::POST)
            .uri(format!("/pair/revoke/{id}"))
            .extension(lan_connect_info())
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn revoke_returns_204_even_for_unknown_id() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let app = build_pairing_router(
            pairing,
            store,
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::POST)
            .uri("/pair/revoke/99999")
            .extension(loopback_connect_info())
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn ports_limits_all_failed_auth_but_never_valid_tokens_or_leaks_on_store_failure() {
        for invalid in [
            None,
            Some("Bearer unknown"),
            Some("invalid scheme"),
            Some("Bearer "),
        ] {
            let (_dir, store, pairing) = fresh_store_and_pairing();
            let token = store.issue("synthetic").unwrap();
            let app = build_pairing_router(
                pairing,
                store.clone(),
                Arc::new(tokio::sync::RwLock::new(sample_info())),
                sample_defaults(),
            );
            for n in 0..32 {
                let mut request = Request::builder().uri("/ports");
                if let Some(invalid) = invalid {
                    request = request.header("authorization", invalid);
                }
                let response = app
                    .clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    if n < 30 {
                        StatusCode::UNAUTHORIZED
                    } else {
                        StatusCode::TOO_MANY_REQUESTS
                    }
                );
            }
            let valid = || {
                Request::builder()
                    .uri("/ports")
                    .header("authorization", format!("Bearer {}", token.token))
                    .body(Body::empty())
                    .unwrap()
            };
            assert_eq!(
                app.clone().oneshot(valid()).await.unwrap().status(),
                StatusCode::OK
            );
            store.revoke(token.id).unwrap();
            assert_eq!(
                app.clone().oneshot(valid()).await.unwrap().status(),
                StatusCode::TOO_MANY_REQUESTS
            );
            // A revoked token remains pre-rejected with 429 once the failure
            // budget is exhausted (never hits SQLite), whereas an active token
            // still reaches TokenStore::validate and returns 500 with an empty
            // body on store failure (no DB error leakage).
            let active = store.issue("synthetic-active").unwrap();
            store.break_validation_for_test();
            let response = app
                .oneshot(
                    Request::builder()
                        .uri("/ports")
                        .header("authorization", format!("Bearer {}", active.token))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(
                axum::body::to_bytes(response.into_body(), 1024)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn ports_requires_a_live_bearer_and_returns_newly_ready_ports() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let code = pairing.issue_code().await;
        let token = pairing.enroll(&code, "synthetic").await.unwrap();
        let info = Arc::new(tokio::sync::RwLock::new(sample_info()));
        let app = build_pairing_router(pairing, store.clone(), info.clone(), sample_defaults());
        for bearer in [None, Some("unknown")] {
            let mut request = Request::builder().uri("/ports");
            if let Some(bearer) = bearer {
                request = request.header("authorization", format!("Bearer {bearer}"));
            }
            assert_eq!(
                app.clone()
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        info.write().await.ports.omlx = Some(8001);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ports")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["omlx"],
            8001
        );
        store.revoke(store.list().unwrap()[0].id).unwrap();
        assert_eq!(
            app.oneshot(
                Request::builder()
                    .uri("/ports")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .unwrap()
            .status(),
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn info_returns_snapshot_with_configured_ports() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let app = build_pairing_router(
            pairing,
            store,
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::GET)
            .uri("/info")
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["host"], "test-host");
        assert_eq!(parsed["version"], "9.9.9");
        assert_eq!(parsed["ports"]["ollama"], 11435);
        assert_eq!(parsed["ports"]["pairing"], 11436);
        assert_eq!(parsed["ports"]["vocab"], 11437);
        assert!(parsed["ports"]["lmstudio"].is_null());
    }

    #[tokio::test]
    async fn info_requires_no_auth_or_loopback() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let app = build_pairing_router(
            pairing,
            store,
            std::sync::Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let req = Request::builder()
            .method(Method::GET)
            .uri("/info")
            .extension(lan_connect_info())
            .body(Body::empty())
            .unwrap();

        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ai_capabilities_auth_reasons_rate_limit_case_insensitive_and_touch() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let issued = store.issue("clinic-laptop").unwrap();
        assert!(store.list().unwrap()[0].last_seen_at.is_none());

        let app = build_pairing_router(
            pairing,
            store.clone(),
            Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        // Missing bearer -> 401 + x-auth-reason: missing-bearer.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/ai/capabilities")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("missing-bearer")
        );

        // Non-ASCII / malformed bearer -> 401 + x-auth-reason: missing-bearer.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/ai/capabilities")
                    .header("authorization", "Bearer bad token with spaces")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("missing-bearer")
        );

        // Bad bearer -> 401 + x-auth-reason: unknown-token.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/ai/capabilities")
                    .header("authorization", "Bearer not-a-real-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("unknown-token")
        );

        // Case-insensitive RFC 7235 `bearer` scheme succeeds and touches last_seen_at.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/ai/capabilities")
                    .header("authorization", format!("bearer {}", issued.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let caps: AiCapabilities = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(caps.schema_version, 1);
        assert_eq!(caps.providers.len(), 3);
        assert!(
            store.list().unwrap()[0].last_seen_at.is_some(),
            "validated bearer must call store.touch(client_id)"
        );

        // Drain the rest of the 30/min failure budget (3 failed attempts already consumed).
        for _ in 0..27 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/v1/ai/capabilities")
                        .header("authorization", "Bearer nope")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Next failure hits 429 + x-auth-reason: rate-limited.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/ai/capabilities")
                    .header("authorization", "Bearer nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("rate-limited")
        );

        // Valid token (even uppercase BEARER) is NEVER throttled by failed-auth exhaustion.
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/v1/ai/capabilities")
                    .header("authorization", format!("BEARER {}", issued.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ports_shares_x_auth_reason_and_case_insensitive_bearer() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let issued = store.issue("room-2").unwrap();
        let app = build_pairing_router(
            pairing,
            store.clone(),
            Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
        );

        let missing = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ports")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            missing
                .headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("missing-bearer")
        );

        let bad = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ports")
                    .header("authorization", "bearer bogus")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            bad.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("unknown-token")
        );

        let ok = app
            .oneshot(
                Request::builder()
                    .uri("/ports")
                    .header("authorization", format!("bearer {}", issued.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert!(store.list().unwrap()[0].last_seen_at.is_some());
    }

    #[tokio::test]
    async fn exhausted_failure_budget_rejects_unknown_token_before_validator_permit() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let ai_capabilities = Arc::new(AiCapabilitiesService::new(
            Arc::new(tokio::sync::RwLock::new(ReadinessState::new())),
            sample_defaults(),
            AiUpstreamEndpoints::default(),
        ));
        // Zero validator permits: any request that tries to acquire a validator
        // permit before rate-limit admission control will hang forever.
        let app = build_pairing_router_inner(
            pairing,
            store,
            Arc::new(tokio::sync::RwLock::new(sample_info())),
            sample_defaults(),
            ai_capabilities,
            Arc::new(tokio::sync::Semaphore::new(0)),
        );

        // Drain the 30/min failure budget via missing-bearer requests (no permit needed).
        for _ in 0..30 {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/ports")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        }

        // Now an unknown bearer MUST be rejected with 429 before attempting to
        // acquire a validator permit or hitting SQLite.
        let resp = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            app.oneshot(
                Request::builder()
                    .uri("/ports")
                    .header("authorization", "Bearer attacker-guess")
                    .body(Body::empty())
                    .unwrap(),
            ),
        )
        .await
        .expect("pre-validation 429 must not block on validator permits")
        .unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get("x-auth-reason")
                .and_then(|v| v.to_str().ok()),
            Some("rate-limited")
        );
    }

    #[tokio::test]
    async fn authenticated_v1_info_requires_bearer_and_returns_snapshot() {
        let (_dir, store, pairing) = fresh_store_and_pairing();
        let issued = store.issue("room-3").unwrap();
        let mut info = sample_info();
        info.tailscale = Some("clinic.tail-abc.ts.net".to_string());
        let app = build_pairing_router(
            pairing,
            store,
            Arc::new(tokio::sync::RwLock::new(info)),
            sample_defaults(),
        );

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let authed = app
            .oneshot(
                Request::builder()
                    .uri("/v1/info")
                    .header("authorization", format!("Bearer {}", issued.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authed.status(), StatusCode::OK);
        let body = axum::body::to_bytes(authed.into_body(), 1024 * 64)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            v.get("tailscale").and_then(|x| x.as_str()),
            Some("clinic.tail-abc.ts.net")
        );
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    fn cfg_with_tokens_at(path: PathBuf, key: [u8; 32], api_key: &str) -> SharingConfig {
        SharingConfig {
            friendly_name: "test-server".into(),
            ollama_proxy_port: 11435,
            whisper_proxy_port: 8081,
            pairing_port: 11436,
            whisper_internal_port: 8080,
            lmstudio_internal_port: None,
            lmstudio_proxy_port: None,
            omlx_internal_port: None,
            omlx_proxy_port: None,
            vocab_port: 11437,
            token_store_path: path,
            token_store_key: key,
            cohere_server_binary: None,
            cohere_runtime_verifier: None,
            binary_dir: PathBuf::from("/tmp"),
            whisper_model_path: PathBuf::from("/tmp/model.bin"),
            whisper_internal_api_key: api_key.to_string(),
            version: "9.9.9".into(),
            defaults: ServerDefaults::default(),
            secondary_engine: None,
            secondary_internal_port: 8082,
            tls_dir: None,
        }
    }

    #[test]
    fn sharing_config_default_has_expected_ports() {
        let c = SharingConfig::default();
        assert_eq!(c.ollama_proxy_port, 11435);
        assert_eq!(c.whisper_proxy_port, 8081);
        assert_eq!(c.pairing_port, 11436);
        assert_eq!(c.whisper_internal_port, 8080);
        assert_eq!(c.vocab_port, 11437);
    }

    #[test]
    fn sharing_config_default_has_no_optional_providers() {
        let c = SharingConfig::default();
        assert!(c.lmstudio_internal_port.is_none());
        assert!(c.lmstudio_proxy_port.is_none());
        assert!(c.omlx_internal_port.is_none());
        assert!(c.omlx_proxy_port.is_none());
    }

    #[test]
    fn sharing_config_debug_redacts_token_store_key() {
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let c = cfg_with_tokens_at(PathBuf::from("/tmp/x"), key, "irrelevant");
        let dbg = format!("{:?}", c);
        assert!(
            dbg.contains("<redacted: 32 bytes>"),
            "Debug must redact key marker; got: {dbg}"
        );
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        assert!(
            !dbg.to_lowercase().contains(&hex),
            "Debug must not contain key bytes as hex"
        );
    }

    #[test]
    fn sharing_config_debug_redacts_whisper_internal_api_key() {
        let api_key = "secret-key-DO-NOT-LEAK-12345";
        let c = cfg_with_tokens_at(PathBuf::from("/tmp/x"), [0u8; 32], api_key);
        let dbg = format!("{:?}", c);
        assert!(
            dbg.contains("<redacted>"),
            "Debug must contain redacted marker for api key; got: {dbg}"
        );
        assert!(
            !dbg.contains(api_key),
            "Debug must not contain literal api key"
        );
    }

    #[test]
    fn whisper_model_label_strips_ggml_prefix_and_bin_suffix() {
        assert_eq!(
            whisper_model_label(std::path::Path::new("/models/ggml-large-v3-turbo.bin")),
            "large-v3-turbo"
        );
        // Unusual shapes still yield something non-empty rather than "".
        assert_eq!(
            whisper_model_label(std::path::Path::new("/models/custom.bin")),
            "custom"
        );
        assert_eq!(whisper_model_label(std::path::Path::new("/")), "whisper");
    }

    #[test]
    fn whisper_proxy_config_carries_a_synthetic_model_listing() {
        let dir = tempdir().unwrap();
        let c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        let svc = SharingService::new(c).unwrap();

        let whisper = svc
            .proxy_config_for(UpstreamKind::Whisper, "http://127.0.0.1:8080")
            .expect("whisper proxy config");
        assert_eq!(
            whisper.synthetic_models.as_deref(),
            Some(["model".to_string()].as_slice()),
            "whisper proxy must answer /v1/models itself"
        );

        // Ollama answers /api/tags natively — leave its listing alone.
        let ollama = svc
            .proxy_config_for(UpstreamKind::Ollama, "http://127.0.0.1:11434")
            .expect("ollama proxy config");
        assert!(ollama.synthetic_models.is_none());
    }

    #[test]
    fn cohere_proxy_reports_the_selected_model_and_engine() {
        let dir = tempdir().unwrap();
        let mut config = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        config.cohere_server_binary =
            Some((dir.path().join("transcribe-server"), 1, "synthetic".into()));
        config.whisper_model_path = dir.path().join("cohere-transcribe-2.0-nano");
        let service = SharingService::new(config).unwrap();
        let proxy = service
            .proxy_config_for(UpstreamKind::Whisper, "http://127.0.0.1:8080")
            .unwrap();
        assert_eq!(proxy.stt_engine.as_deref(), Some("cohere"));
        assert_eq!(
            proxy.synthetic_models.unwrap(),
            vec!["cohere-transcribe-2.0-nano"]
        );
    }

    #[test]
    fn sharing_service_new_creates_token_store_on_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tokens.db");
        let c = cfg_with_tokens_at(path.clone(), [0u8; 32], "k");
        let _svc = SharingService::new(c).expect("new() should succeed");
        assert!(path.exists(), "token store db should be created on disk");
    }

    #[cfg(unix)]
    #[test]
    fn sharing_service_new_returns_token_store_error_on_unwritable_path() {
        // A path under /dev/null/... can't be created because /dev/null isn't a directory.
        // Unix-specific because /dev/null doesn't resolve the same way on Windows.
        let c = cfg_with_tokens_at(
            PathBuf::from("/dev/null/cannot-create/tokens.db"),
            [0u8; 32],
            "k",
        );
        match SharingService::new(c) {
            Ok(_) => panic!("expected TokenStore error, but new() succeeded"),
            Err(e) => assert!(
                matches!(e, SharingError::TokenStore(_)),
                "expected TokenStore variant, got {e:?}"
            ),
        }
    }

    #[tokio::test]
    async fn stopping_a_paused_watcher_prevents_old_listeners_on_engine_restart() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let backend = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&backend)
            .await;
        let dir = tempdir().unwrap();
        let mut ports = TestPorts::default();
        let proxy_port = ports.listener_port();
        let config = SharingConfig {
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [7; 32],
            whisper_internal_port: backend.address().port(),
            whisper_proxy_port: proxy_port,
            ..Default::default()
        };
        let mut old = SharingService::new(config.clone()).unwrap();
        ports.install(&mut old);
        let old = Arc::new(old);
        *old.running.lock().await = true;
        old.spawn_readiness_watcher(reqwest::Client::new());
        assert!(old.watcher.lock().unwrap().is_some());
        // Probe only STT, so the barrier is specifically on the listener being replaced.
        old.readiness
            .write()
            .await
            .retain(|kind, _| *kind == UpstreamKind::Whisper);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *old.before_watcher_bind.lock().unwrap() = Some((entered.clone(), release.clone()));
        let worker = old.clone();
        let pass = tokio::spawn(async move {
            worker
                .bind_ready_upstreams_once(&reqwest::Client::new())
                .await
        });
        entered.notified().await;
        let stopping = old.clone();
        let stop = tokio::spawn(async move { stopping.stop().await });
        // Synchronize on stop's actual running gate, not a timed sleep.
        loop {
            if !*old.running.lock().await {
                break;
            }
            tokio::task::yield_now().await;
        }
        release.notify_one();
        pass.await.unwrap();
        stop.await.unwrap().unwrap();
        assert!(old.handles.lock().await.is_empty());
        assert!(old.watcher.lock().unwrap().is_none());
        assert!(!old.readiness.read().await[&UpstreamKind::Whisper].proxy_bound);
        let mut next_config = config;
        next_config.cohere_server_binary = Some((dir.path().join("server"), 1, "synthetic".into()));
        let mut next = SharingService::new(next_config).unwrap();
        ports.install(&mut next);
        *next.running.lock().await = true;
        next.readiness
            .write()
            .await
            .retain(|kind, _| *kind == UpstreamKind::Whisper);
        next.bind_ready_upstreams_once(&reqwest::Client::new())
            .await;
        let token = next.token_store().issue("synthetic").unwrap();
        let response = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{proxy_port}/v1/models"))
            .bearer_auth(token.token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["x-ferriscribe-stt-engine"], "cohere");
        next.stop().await.unwrap();
    }

    #[tokio::test]
    async fn sharing_service_status_when_not_running_reports_disabled() {
        let dir = tempdir().unwrap();
        let c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        let svc = SharingService::new(c).unwrap();
        let s = svc.status().await;
        assert!(!s.enabled);
        assert!(!s.ollama_ok);
        assert!(!s.whisper_ok);
        assert!(!s.lmstudio_ok);
        assert!(!s.mdns_ok);
        assert!(!s.pairing_ok);
        assert_eq!(s.paired_clients, 0);
    }

    #[tokio::test]
    async fn sharing_service_status_counts_paired_clients_when_stopped() {
        let dir = tempdir().unwrap();
        let c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        let svc = SharingService::new(c).unwrap();
        let pairing = svc.pairing_state();
        let code = pairing.issue_code().await;
        let _token = pairing.enroll(&code, "client-a").await.unwrap();
        let s = svc.status().await;
        assert_eq!(s.paired_clients, 1);
        assert!(!s.enabled);
    }

    #[tokio::test]
    async fn sharing_service_stop_is_idempotent_when_never_started() {
        let dir = tempdir().unwrap();
        let c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        let svc = SharingService::new(c).unwrap();
        svc.stop().await.expect("first stop should be Ok");
        svc.stop().await.expect("second stop should also be Ok");
    }

    #[tokio::test]
    async fn status_reflects_readiness_cache_not_running_flag() {
        let dir = tempdir().unwrap();
        let mut c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        // Mark LM Studio and oMLX as configured candidates (office mode default).
        c.lmstudio_internal_port = Some(1234);
        c.lmstudio_proxy_port = Some(1235);
        c.omlx_internal_port = Some(8000);
        c.omlx_proxy_port = Some(8001);
        let svc = SharingService::new(c).unwrap();

        // Force the cache into a mixed state without calling start() (which
        // needs real upstreams). Ollama ok, whisper ok, lmstudio not, omlx ok.
        {
            let mut r = svc.readiness.write().await;
            let ollama = r.get_mut(&UpstreamKind::Ollama).unwrap();
            ollama.proxy_bound = true;
            ollama.last_probe_ok = true;
            let whisper = r.get_mut(&UpstreamKind::Whisper).unwrap();
            whisper.proxy_bound = true;
            whisper.last_probe_ok = true;
            let lmstudio = r.get_mut(&UpstreamKind::LmStudio).unwrap();
            lmstudio.proxy_bound = true;
            lmstudio.last_probe_ok = false;
            let omlx = r.get_mut(&UpstreamKind::Omlx).unwrap();
            omlx.proxy_bound = true;
            omlx.last_probe_ok = true;
            // Simulate start() having run: running=true.
            *svc.running.lock().await = true;
        }

        let s = svc.status().await;
        assert!(s.enabled);
        assert!(s.ollama_ok, "ollama reflects probe cache");
        assert!(s.whisper_ok, "whisper reflects probe cache");
        assert!(
            !s.lmstudio_ok,
            "lmstudio reflects probe cache (not running flag)"
        );
        assert!(s.omlx_ok, "omlx reflects probe cache");
    }

    #[tokio::test]
    async fn status_and_bound_probe_targets_require_proxy_bound() {
        let dir = tempdir().unwrap();
        let mut c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        c.lmstudio_internal_port = Some(1234);
        c.lmstudio_proxy_port = Some(1235);
        c.omlx_internal_port = Some(8000);
        c.omlx_proxy_port = Some(8001);
        let svc = SharingService::new(c).unwrap();

        {
            let mut r = svc.readiness.write().await;
            // Upstreams answered probes, but NO proxy is bound (e.g. busy port).
            for kind in [
                UpstreamKind::Ollama,
                UpstreamKind::Whisper,
                UpstreamKind::LmStudio,
                UpstreamKind::Omlx,
            ] {
                let st = r.get_mut(&kind).unwrap();
                st.proxy_bound = false;
                st.last_probe_ok = true;
            }
            *svc.running.lock().await = true;
        }

        let r = svc.readiness.read().await;
        assert!(
            svc.bound_probe_targets(&r).is_empty(),
            "bound_probe_targets must skip upstreams whose proxy is not bound"
        );
        drop(r);

        let s = svc.status().await;
        assert!(s.enabled);
        assert!(!s.ollama_ok, "unbound ollama proxy must not report ok");
        assert!(!s.whisper_ok, "unbound whisper proxy must not report ok");
        assert!(!s.lmstudio_ok, "unbound lmstudio proxy must not report ok");
        assert!(!s.omlx_ok, "unbound omlx proxy must not report ok");
    }

    #[tokio::test]
    async fn omlx_port_advertised_only_when_proxy_bound() {
        let dir = tempdir().unwrap();
        let mut c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
        c.omlx_internal_port = Some(8000);
        c.omlx_proxy_port = Some(8001);
        let svc = SharingService::new(c).unwrap();

        // Not bound yet → /info omits the omlx port.
        svc.rebuild_info_snapshot().await;
        assert_eq!(svc.info.read().await.ports.omlx, None);

        // Watcher brings it online → /info advertises the proxy port.
        {
            let mut r = svc.readiness.write().await;
            r.get_mut(&UpstreamKind::Omlx).unwrap().proxy_bound = true;
        }
        svc.rebuild_info_snapshot().await;
        assert_eq!(svc.info.read().await.ports.omlx, Some(8001));
    }

    /// Own every allocated port for the entire fixture lifetime, including
    /// after the gate drops an unready proxy's clone. A reservation does NOT
    /// mean a proxy is serving: readiness and HTTP assertions measure that.
    #[derive(Default)]
    struct TestPorts {
        listeners: HashMap<u16, std::net::TcpListener>,
        unavailable: Vec<tokio::net::TcpSocket>,
    }

    impl TestPorts {
        fn listener_port(&mut self) -> u16 {
            let listener = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            self.listeners.insert(port, listener);
            port
        }

        // Bound but NOT listening: connections cannot establish, while no other
        // test/process can turn this deliberately unready upstream into a server.
        fn unavailable_port(&mut self) -> u16 {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind("0.0.0.0:0".parse().unwrap()).unwrap();
            let port = socket.local_addr().unwrap().port();
            self.unavailable.push(socket);
            port
        }

        fn install(&self, service: &mut SharingService) {
            service.test_listeners = self
                .listeners
                .iter()
                .map(|(&port, listener)| (port, listener.try_clone().unwrap()))
                .collect();
        }

        async fn assert_owned(&self) {
            let ports = self.listeners.keys().copied().chain(
                self.unavailable
                    .iter()
                    .map(|socket| socket.local_addr().unwrap().port()),
            );
            for port in ports {
                let stolen = tokio::net::TcpListener::bind(("0.0.0.0", port)).await;
                assert!(
                    matches!(stolen, Err(ref e) if e.kind() == std::io::ErrorKind::AddrInUse),
                    "fixture must own port {port} continuously"
                );
            }
        }
    }

    #[tokio::test]
    async fn fixture_owns_port_before_service_start() {
        let mut ports = TestPorts::default();
        let port = ports.listener_port();
        let stolen = tokio::net::TcpListener::bind(("0.0.0.0", port)).await;
        assert!(
            matches!(stolen, Err(ref e) if e.kind() == std::io::ErrorKind::AddrInUse),
            "fixture must own the port continuously, not release it before start"
        );
    }

    #[tokio::test]
    async fn unavailable_fixture_port_cannot_be_stolen_or_connected() {
        let mut ports = TestPorts::default();
        let port = ports.unavailable_port();
        ports.assert_owned().await;
        // Darwin can drop the SYN rather than send RST for a bound but
        // non-listening socket. Both timeout and refusal mean unavailable.
        let connection = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await;
        match connection {
            Err(_) => {}
            Ok(Err(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::TimedOut
                ) => {}
            other => panic!("non-listening reservation must not connect: {other:?}"),
        }
    }

    async fn assert_pairing_serves(svc: &SharingService) {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        let response = client
            .get(format!("http://127.0.0.1:{}/info", svc.config.pairing_port))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let info: serde_json::Value = response.json().await.unwrap();
        assert_eq!(info["ports"]["pairing"], svc.config.pairing_port);
        assert_eq!(info["host"], svc.config.friendly_name);
    }

    /// Regression: a busy OPTIONAL proxy port (here: LM Studio's, held by a
    /// foreign listener) must not abort Start sharing — the server still
    /// starts, and the ready-but-unbindable upstream is not reported or
    /// advertised as bound. The busy port stays occupied for the whole test.
    #[tokio::test]
    async fn start_survives_busy_optional_proxy_port() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A live LM Studio "upstream" so the gate marks it ready.
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&upstream)
            .await;
        let lmstudio_internal: u16 = upstream
            .uri()
            .rsplit(':')
            .next()
            .and_then(|s| s.parse().ok())
            .expect("wiremock uri must end in :port");

        // Foreign listener squatting on the proxy port. Must bind the same
        // wildcard address the proxy uses — a loopback-only squatter
        // coexists with 0.0.0.0 on macOS (SO_REUSEADDR) and wouldn't
        // actually conflict.
        let busy = tokio::net::TcpListener::bind(("0.0.0.0", 0)).await.unwrap();
        let busy_proxy = busy.local_addr().unwrap().port();

        let Some(bin_dir) = verified_fake_whisper_dir() else {
            return;
        };
        let dir = tempdir().unwrap();
        let mut ports = TestPorts::default();
        // Free ephemeral loopback port: whisper_supervisor::start() performs a
        // fail-closed bind check on 127.0.0.1:port (which collides with a
        // non-listening 0.0.0.0 socket on Linux), while the `"never"` model
        // sentinel keeps the fake whisper-server unready.
        let whisper_internal = {
            let l = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            l.local_addr().unwrap().port()
        };
        let c = SharingConfig {
            friendly_name: "busy-port-test".into(),
            ollama_proxy_port: ports.listener_port(),
            whisper_proxy_port: ports.listener_port(),
            pairing_port: ports.listener_port(),
            whisper_internal_port: whisper_internal,
            lmstudio_internal_port: Some(lmstudio_internal),
            lmstudio_proxy_port: Some(busy_proxy),
            omlx_internal_port: None,
            omlx_proxy_port: None,
            vocab_port: ports.unavailable_port(),
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [0u8; 32],
            cohere_server_binary: None,
            cohere_runtime_verifier: None,
            binary_dir: bin_dir.path().to_path_buf(),
            whisper_model_path: PathBuf::from("never"),
            whisper_internal_api_key: "k".into(),
            version: "9.9.9".into(),
            defaults: ServerDefaults::default(),
            secondary_engine: None,
            secondary_internal_port: 8082,
            tls_dir: None,
        };
        let mut svc = SharingService::new(c).unwrap();
        ports.install(&mut svc);
        ports.assert_owned().await;

        svc.start_with_gate(std::time::Duration::ZERO)
            .await
            .expect("start must survive a busy optional proxy port");

        ports.assert_owned().await;
        assert_pairing_serves(&svc).await;

        // Upstream answered, but the proxy couldn't bind → NOT reported bound.
        {
            let r = svc.readiness.read().await;
            let lm = r[&UpstreamKind::LmStudio];
            assert!(lm.last_probe_ok, "upstream is up; probe should have passed");
            assert!(!lm.proxy_bound, "proxy port is busy; must not be bound");
        }
        // And /info must not advertise the busy port.
        let info = svc.info.read().await;
        assert_eq!(
            info.ports.lmstudio, None,
            "busy proxy port must not be advertised"
        );

        let _ = svc.stop().await;
    }

    /// Gate test: an unready upstream must NOT get its proxy bound. We use the
    /// whisper upstream for this because its internal port is configurable —
    /// point it at an owned non-listening socket, and the gate probe
    /// will fail. (Ollama/LM Studio upstream URLs are host-fixed at 11434/1234,
    /// so we don't assert on them — a real Ollama on the dev box would make
    /// such an assertion flaky.) Uses ephemeral ports for all listeners to
    /// avoid colliding with a running server or other tests.
    #[tokio::test]
    async fn start_gates_unready_upstream_out_of_advertisement() {
        // The assertions below are about the readiness GATE, not the whisper
        // supervisor. Use a private temp dir with a stamped stand-in binary
        // (`"never"` model sentinel keeps whisper-server unready without
        // binding `whisper_internal`).
        let Some(bin_dir) = verified_fake_whisper_dir() else {
            return;
        };
        let mut ports = TestPorts::default();
        let whisper_proxy = ports.listener_port();
        let pairing = ports.listener_port();
        // Free ephemeral loopback port so whisper_supervisor::start()'s
        // fail-closed bind check passes on Linux while the `"never"` model
        // sentinel keeps whisper unready → proxy must NOT be bound and must be
        // omitted from /info.
        let whisper_internal = {
            let l = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            l.local_addr().unwrap().port()
        };

        let dir = tempdir().unwrap();
        let c = SharingConfig {
            friendly_name: "gate-test".into(),
            ollama_proxy_port: ports.listener_port(),
            whisper_proxy_port: whisper_proxy,
            pairing_port: pairing,
            whisper_internal_port: whisper_internal,
            lmstudio_internal_port: None,
            lmstudio_proxy_port: None,
            omlx_internal_port: None,
            omlx_proxy_port: None,
            vocab_port: ports.unavailable_port(),
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [0u8; 32],
            cohere_server_binary: None,
            cohere_runtime_verifier: None,
            binary_dir: bin_dir.path().to_path_buf(),
            whisper_model_path: PathBuf::from("never"),
            whisper_internal_api_key: "k".into(),
            version: "9.9.9".into(),
            defaults: ServerDefaults::default(),
            secondary_engine: None,
            secondary_internal_port: 8082,
            tls_dir: None,
        };
        let mut svc = SharingService::new(c).unwrap();
        ports.install(&mut svc);
        ports.assert_owned().await;

        // Zero-length gate: probe once, move on. whisper_internal has nothing
        // listening, so whisper must be unready.
        svc.start_with_gate(std::time::Duration::ZERO)
            .await
            .expect("start");

        // The gate has dropped its unready clone, but the fixture still owns
        // the number. No proxy is serving merely because it is reserved.
        ports.assert_owned().await;
        assert_pairing_serves(&svc).await;
        let r = svc.readiness.read().await;
        assert!(
            !r[&UpstreamKind::Whisper].proxy_bound,
            "whisper must not be gated up (internal port {} has nothing listening)",
            whisper_internal,
        );
        assert!(
            !r[&UpstreamKind::Whisper].last_probe_ok,
            "whisper probe must have failed",
        );
        drop(r);

        // whisper omitted from /info (its slot is always None in the snapshot
        // when not bound — see rebuild_info_snapshot which only gates lmstudio;
        // whisper/ollama ports are always present in /info since clients need a
        // stable map. So we assert the ready-subset behavior via the readiness
        // cache above, which is the source of truth for status()).
        let info = svc.info.read().await;
        assert_eq!(
            info.ports.pairing,
            Some(pairing),
            "pairing always advertised"
        );

        // Clean up so the spawned pairing task doesn't outlive the test.
        let _ = svc.stop().await;
    }

    /// Watcher test: a configured-but-unbound whisper upstream (simulating
    /// "came up after the gate") is brought online by one watcher pass. The
    /// proxy binds, /info advertises whisper, and the watch channel fires.
    ///
    /// We test the watcher's bind path directly (no start_with_gate call) to
    /// keep the assertion isolated from the gate's own binding — calling both
    /// would race on the proxy port. The whisper upstream is a wiremock mock
    /// on an ephemeral port (configurable via whisper_internal_port); ollama
    /// and lmstudio are left unconfigured so only whisper is probed.
    #[tokio::test]
    async fn watcher_binds_late_upstream_and_re_advertises() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Stand up a mock whisper upstream returning 200 on /health (the
        // whisper.cpp server readiness endpoint — it has no /v1/models).
        let upstream = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"status":"ok"}"#))
            .mount(&upstream)
            .await;
        // The mock server's port IS the whisper_internal_port.
        // wiremock's uri() looks like "http://127.0.0.1:12345".
        let whisper_internal: u16 = upstream
            .uri()
            .rsplit(':')
            .next()
            .and_then(|s| s.parse().ok())
            .expect("wiremock uri must end in :port");

        let mut ports = TestPorts::default();
        let whisper_proxy = ports.listener_port();

        let dir = tempdir().unwrap();
        let c = SharingConfig {
            friendly_name: "watcher-test".into(),
            ollama_proxy_port: ports.listener_port(),
            whisper_proxy_port: whisper_proxy,
            pairing_port: ports.listener_port(),
            whisper_internal_port: whisper_internal,
            lmstudio_internal_port: None,
            lmstudio_proxy_port: None,
            omlx_internal_port: None,
            omlx_proxy_port: None,
            vocab_port: ports.unavailable_port(),
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [0u8; 32],
            cohere_server_binary: None,
            cohere_runtime_verifier: None,
            binary_dir: PathBuf::from("/tmp"),
            whisper_model_path: PathBuf::from("/tmp/model.bin"),
            whisper_internal_api_key: "k".into(),
            version: "9.9.9".into(),
            defaults: ServerDefaults::default(),
            secondary_engine: None,
            secondary_internal_port: 8082,
            tls_dir: None,
        };
        let mut svc = SharingService::new(c).unwrap();
        ports.install(&mut svc);
        ports.assert_owned().await;
        let svc = Arc::new(svc);
        // Whisper starts configured-but-unbound in new(); simulate "running"
        // so the watcher's loop guard would pass (not strictly needed for the
        // one-shot call, but mirrors reality).
        *svc.running.lock().await = true;

        // Subscribe before the watcher pass so we can observe the change.
        let mut rx = svc.readiness_changes();
        let _ = rx.borrow_and_update(); // drain current state

        // Run one watcher pass: it probes whisper_internal (the mock, up) →
        // ready → binds the proxy, updates /info, fires the watch channel.
        let probe_client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap();
        svc.bind_ready_upstreams_once(&probe_client).await;
        ports.assert_owned().await;

        // An idle reservation would accept TCP but never serve this request.
        // Exercise the real auth proxy, with a real token and upstream body.
        let code = svc.pairing.issue_code().await;
        let token = svc.pairing.enroll(&code, "watcher-client").await.unwrap();
        let response = probe_client
            .get(format!("http://127.0.0.1:{whisper_proxy}/health"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(response.text().await.unwrap(), r#"{"status":"ok"}"#);

        // The watch channel must have delivered a new state with whisper bound.
        let changed = tokio::time::timeout(std::time::Duration::from_secs(2), rx.changed()).await;
        assert!(
            changed.is_ok(),
            "watch channel must fire when upstream binds"
        );

        let r = svc.readiness.read().await;
        assert!(
            r[&UpstreamKind::Whisper].proxy_bound,
            "watcher must bind whisper proxy after upstream came up",
        );

        // /info must now advertise the whisper proxy port.
        let info = svc.info.read().await;
        assert_eq!(
            info.ports.whisper,
            Some(whisper_proxy),
            "/info must advertise whisper"
        );

        let _ = svc.stop().await;
    }

    /// Cross-platform helper returning a private temp dir containing a
    /// verified, stamped stand-in `whisper-server` binary (or `None` when no
    /// C compiler / Unix target is available).
    fn verified_fake_whisper_dir() -> Option<tempfile::TempDir> {
        #[cfg(unix)]
        {
            fake_engine_binaries().map(|(dir, _)| dir)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Compile `source` into `output` with the system C compiler. `false`
    /// when no compiler is available, so native tests skip instead of failing.
    #[cfg(unix)]
    fn compile_c(source: &Path, output: &Path) -> bool {
        let compiler = ["cc", "gcc", "clang"].into_iter().find(|cc| {
            std::process::Command::new(cc)
                .arg("--version")
                .output()
                .is_ok()
        });
        let Some(compiler) = compiler else {
            eprintln!("SKIP native STT process tests: no C compiler installed");
            return false;
        };
        std::process::Command::new(compiler)
            .arg("-O0")
            .arg("-o")
            .arg(output)
            .arg(source)
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The fake engine server the supervisor tests compile, reused for the
    /// lazy secondary: `whisper-server` plus a `transcribe-server` copy for
    /// the Cohere role, and the manifest lock that short-circuits the
    /// download. `None` without a C compiler or a manifest entry for this
    /// platform, so the native tests skip instead of failing.
    #[cfg(unix)]
    fn fake_engine_binaries() -> Option<(tempfile::TempDir, PathBuf)> {
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../whisper-manifest.json")).ok()?;
        let key = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => "macos-aarch64",
            ("macos", "x86_64") => "macos-x86_64",
            ("linux", "x86_64") => "linux-x86_64",
            _ => return None,
        };
        let name = manifest["binaries"][key]["binary_name"]
            .as_str()?
            .to_string();
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("fake.c");
        std::fs::write(&source, crate::whisper_supervisor::tests::FAKE_SERVER_C)
            .expect("write fake source");
        let whisper = dir.path().join(&name);
        if !compile_c(&source, &whisper) {
            return None;
        }
        std::fs::copy(&whisper, dir.path().join("transcribe-server")).ok()?;
        WhisperSupervisor::stamp_cached_binary_for_test(dir.path()).ok()?;
        Some((dir, whisper))
    }

    /// The lazy secondary engine, over real child processes (SC-3, R1, R2, R7).
    #[cfg(unix)]
    mod secondary_engine {
        use super::*;
        use crate::auth_proxy::{SttCapabilities, SttEngineCapability, SttRouteError, SttRouter};
        use medical_core::types::settings::LocalSttEngine;

        /// The engine itself must bind its port, so the fixture cannot own
        /// it the way `TestPorts` does. Serializing these tests and holding
        /// each port until the moment of the cold start keeps the window in
        /// which a parallel fixture could take it as small as possible.
        async fn serialized() -> tokio::sync::MutexGuard<'static, ()> {
            static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
            LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
                .lock()
                .await
        }

        /// A loopback port nobody is using, reserved until `release` drops.
        struct ReservedPort(std::net::TcpListener);

        impl ReservedPort {
            fn new() -> Self {
                Self(std::net::TcpListener::bind("127.0.0.1:0").expect("free port"))
            }

            fn port(&self) -> u16 {
                self.0.local_addr().expect("local addr").port()
            }
        }

        fn free_port() -> u16 {
            ReservedPort::new().port()
        }

        fn cohere_secondary(dir: &Path) -> SecondaryEngine {
            let binary = dir.join("transcribe-server");
            SecondaryEngine::Cohere {
                server: (
                    binary.clone(),
                    std::fs::metadata(&binary).expect("binary size").len(),
                    medical_core::net::file_sha256(&binary).expect("binary hash"),
                ),
                model_path: "ready".into(),
            }
        }

        fn config(
            dir: &Path,
            primary_port: u16,
            secondary_port: u16,
            secondary: SecondaryEngine,
        ) -> SharingConfig {
            SharingConfig {
                token_store_path: dir.join("tokens.db"),
                token_store_key: [7; 32],
                binary_dir: dir.to_path_buf(),
                whisper_model_path: "ready".into(),
                whisper_internal_port: primary_port,
                secondary_internal_port: secondary_port,
                secondary_engine: Some(secondary),
                cohere_runtime_verifier: Some(Arc::new(|| true)),
                ..Default::default()
            }
        }

        /// PIDs the fake servers recorded for `port`, oldest first.
        fn spawns(dir: &Path, port: u16) -> Vec<u32> {
            std::fs::read_to_string(dir.join("spawns.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter(|line| line.contains(&format!("\t--port\t{port}\t")))
                .filter_map(|line| line.split('\t').next()?.parse().ok())
                .collect()
        }

        fn alive(pid: u32) -> bool {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .output()
                .expect("kill -0")
                .status
                .success()
        }

        /// Poll (bounded) until the process is gone. A reap triggered on
        /// another task closes the port first and collects the child a
        /// moment later — until then it is a zombie that still answers
        /// `kill -0`.
        async fn wait_reaped(pid: u32) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while alive(pid) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "pid {pid} was not reaped"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }

        async fn health(port: u16) -> Option<u16> {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_millis(500))
                .build()
                .ok()?
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                .ok()
                .map(|response| response.status().as_u16())
        }

        async fn wait_ready(port: u16) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while health(port).await != Some(200) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "port {port} never answered /health with 200"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        async fn wait_down(port: u16) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while health(port).await.is_some() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "port {port} still answers /health after the engine was stopped"
                );
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        #[tokio::test]
        async fn secondary_starts_on_the_first_request_only_and_never_moves_the_primary() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            // The engine binds this port itself: free it only now.
            drop(reserved);

            // Installed, but NOT started: a dual-engine host pays no second
            // engine's RAM until a client actually asks for it.
            let cohere = SttEngineCapability {
                id: "cohere".into(),
                label: "Cohere Transcribe 2.0".into(),
                model: "ready".into(),
                available: true,
                active: false,
                running: false,
            };
            assert_eq!(router.capabilities().engines[1], cohere);
            assert!(spawns(dir.path(), secondary_port).is_empty());

            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            assert_eq!(route.engine, "cohere");
            assert_eq!(
                route.backend_url,
                format!("http://127.0.0.1:{secondary_port}")
            );
            assert!(route.in_flight.is_some(), "a request holds the engine");
            wait_ready(secondary_port).await;
            assert!(router.capabilities().engines[1].running);

            // The host's own engine is untouched: headerless (v0.88.x) and
            // explicit-whisper requests keep landing on the primary.
            for requested in [None, Some(LocalSttEngine::Whisper)] {
                let route = router.route(requested).await.expect("primary route");
                assert_eq!(route.engine, "whisper");
                assert_eq!(
                    route.backend_url,
                    format!("http://127.0.0.1:{primary_port}")
                );
                assert!(route.in_flight.is_none());
            }
            assert_eq!(router.capabilities().active_engine, "whisper");
            assert!(spawns(dir.path(), primary_port).is_empty());

            drop(route);
            svc.stop().await.unwrap();
            wait_down(secondary_port).await;
            // stop() must reap the secondary.
            wait_reaped(spawns(dir.path(), secondary_port)[0]).await;
        }

        /// R7: two rooms asking a cold secondary at once must share ONE child
        /// — never race a second spawn onto the same port (EADDRINUSE).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn concurrent_cold_starts_share_one_child() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            // The engine binds this port itself: free it only now.
            drop(reserved);
            let ask = || router.route(Some(LocalSttEngine::Cohere));
            let (a, b, c, d) = tokio::join!(ask(), ask(), ask(), ask());
            for route in [a, b, c, d] {
                let route = route.expect("every concurrent caller is served");
                assert_eq!(
                    route.backend_url,
                    format!("http://127.0.0.1:{secondary_port}")
                );
            }
            wait_ready(secondary_port).await;
            assert_eq!(
                spawns(dir.path(), secondary_port).len(),
                1,
                "one child serves every concurrent caller"
            );
            svc.stop().await.unwrap();
            wait_down(secondary_port).await;
        }

        /// R1: a quiet secondary is evicted, but a request in flight pins it
        /// for as long as it runs — eviction never kills a live transcription.
        #[tokio::test]
        async fn idle_secondary_is_evicted_but_never_under_a_request_in_flight() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let mut svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            {
                let router = Arc::get_mut(&mut svc.stt_engines).expect("sole owner");
                router.idle_after = std::time::Duration::from_millis(600);
            }
            let router = svc.stt_engines.clone();
            // The engine binds this port itself: free it only now.
            drop(reserved);

            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            wait_ready(secondary_port).await;
            let pid = spawns(dir.path(), secondary_port)[0];

            // Far past the idle window, yet one request is still streaming.
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            router.evict_if_idle().await;
            assert!(
                router.capabilities().engines[1].running,
                "an in-flight request must keep the engine loaded"
            );

            // The request finished: the quiet window starts NOW, not at the
            // engine's last spawn.
            drop(route);
            router.evict_if_idle().await;
            assert!(router.capabilities().engines[1].running);

            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            router.evict_if_idle().await;
            assert!(!router.capabilities().engines[1].running);
            wait_down(secondary_port).await;
            // Eviction must reap the child.
            wait_reaped(pid).await;

            // Eviction is not a wedge: the next request cold-starts it again.
            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary restarts after eviction");
            wait_ready(secondary_port).await;
            assert_eq!(spawns(dir.path(), secondary_port).len(), 2);
            drop(route);
            svc.stop().await.unwrap();
            wait_down(secondary_port).await;
        }

        /// The sweep task registered by `start_with_gate` evicts on its own —
        /// RAM comes back after a quiet stretch even if nobody asks again.
        #[tokio::test]
        async fn the_idle_sweeper_evicts_a_quiet_secondary_without_being_asked() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let mut svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            {
                let router = Arc::get_mut(&mut svc.stt_engines).expect("sole owner");
                router.idle_after = std::time::Duration::from_millis(200);
                router.sweep_interval = std::time::Duration::from_millis(20);
            }
            let router = svc.stt_engines.clone();
            // The engine binds this port itself: free it only now.
            drop(reserved);
            let sweeper = router.spawn_idle_sweeper();

            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            wait_ready(secondary_port).await;
            let pid = spawns(dir.path(), secondary_port)[0];
            drop(route);

            // No explicit evict call anywhere below.
            wait_down(secondary_port).await;
            wait_reaped(pid).await;
            assert!(!router.capabilities().engines[1].running);
            sweeper.abort();
            svc.stop().await.unwrap();
        }

        /// R2: `stop()` tears a running secondary down with everything else,
        /// and a stopped service never resurrects it for a late request.
        #[tokio::test]
        async fn stopping_the_service_reaps_a_running_secondary_and_stays_down() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            // The engine binds this port itself: free it only now.
            drop(reserved);
            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            wait_ready(secondary_port).await;
            let pid = spawns(dir.path(), secondary_port)[0];
            drop(route);

            *svc.running.lock().await = true;
            svc.stop().await.unwrap();
            wait_down(secondary_port).await;
            wait_reaped(pid).await;
            assert!(!router.capabilities().engines[1].running);
            assert_eq!(
                router
                    .route(Some(LocalSttEngine::Cohere))
                    .await
                    .unwrap_err(),
                SttRouteError::StartFailed,
                "a stopped service must not start an engine"
            );
            assert_eq!(
                spawns(dir.path(), secondary_port).len(),
                1,
                "the refused request must not spawn a child"
            );
        }

        /// An engine that dies during model load is a start failure (502 for
        /// the client) reported as soon as the child exits — never a hang
        /// until the 60 s deadline — and the port is left free.
        #[tokio::test]
        async fn a_secondary_that_dies_during_startup_fails_fast_and_leaves_the_port_free() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            // A stand-in "engine" that exits the moment it is spawned.
            let exiting = dir.path().join("exiting");
            std::fs::create_dir_all(&exiting).expect("exiting dir");
            std::fs::write(exiting.join("exit.c"), "int main(void) { return 3; }")
                .expect("write source");
            assert!(compile_c(
                &exiting.join("exit.c"),
                &exiting.join("whisper-server"),
            ));
            WhisperSupervisor::stamp_cached_binary_for_test(&exiting)
                .expect("stamp exiting binary receipt");

            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let binary = dir.path().join("transcribe-server");
            let mut c = config(
                dir.path(),
                primary_port,
                secondary_port,
                SecondaryEngine::Whisper {
                    model_path: "ready".into(),
                },
            );
            // Cohere primary, lazy Whisper secondary that dies on spawn.
            c.binary_dir = exiting;
            c.cohere_server_binary = Some((
                binary.clone(),
                std::fs::metadata(&binary).expect("binary size").len(),
                medical_core::net::file_sha256(&binary).expect("binary hash"),
            ));
            let svc = SharingService::new(c).unwrap();
            let router = svc.stt_engines.clone();
            // The engine binds this port itself: free it only now.
            drop(reserved);

            let route = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                router.route(Some(LocalSttEngine::Whisper)),
            )
            .await
            .expect("a dying engine fails fast, not at the 60 s deadline");
            assert_eq!(route.unwrap_err(), SttRouteError::StartFailed);
            wait_down(secondary_port).await;
            assert!(!router.capabilities().engines[0].running);
            svc.stop().await.unwrap();
        }

        fn entry(
            id: &str,
            model: &str,
            available: bool,
            active: bool,
            running: bool,
        ) -> SttEngineCapability {
            let cohere = id == "cohere";
            SttEngineCapability {
                id: id.into(),
                label: if cohere {
                    "Cohere Transcribe 2.0"
                } else {
                    "Whisper"
                }
                .into(),
                model: model.into(),
                available,
                active,
                running,
            }
        }

        /// SC-2: the capability document for each host shape, and the
        /// listing a legacy client reads off `/v1/models`.
        #[test]
        fn capabilities_describe_whisper_only_cohere_only_and_dual_hosts() {
            let dir = tempdir().unwrap();
            let base = || SharingConfig {
                token_store_path: dir.path().join("tokens.db"),
                token_store_key: [7; 32],
                binary_dir: dir.path().to_path_buf(),
                whisper_model_path: PathBuf::from("/models/ggml-large-v3-turbo.bin"),
                ..Default::default()
            };

            // Whisper-only host.
            let whisper_only = SharingService::new(base()).unwrap();
            assert_eq!(
                whisper_only.stt_engines.capabilities(),
                SttCapabilities {
                    active_engine: "whisper".into(),
                    engines: vec![
                        entry("whisper", "large-v3-turbo", true, true, true),
                        entry("cohere", "", false, false, false),
                    ],
                }
            );
            assert_eq!(
                whisper_only.stt_engines.model_listing(),
                vec![("large-v3-turbo".to_string(), "whisper.cpp".to_string())]
            );
            assert_eq!(
                block_on_route(&whisper_only.stt_engines, LocalSttEngine::Cohere).unwrap_err(),
                SttRouteError::Unavailable
            );

            // Cohere-only host: the headerless request lands on Cohere.
            let binary = dir.path().join("transcribe-server");
            std::fs::write(&binary, b"synthetic").unwrap();
            let mut cohere_only = base();
            cohere_only.cohere_server_binary = Some((binary.clone(), 9, "synthetic".into()));
            cohere_only.whisper_model_path = PathBuf::from("/models/cohere-transcribe-2.0-nano");
            let cohere_only = SharingService::new(cohere_only).unwrap();
            assert_eq!(
                cohere_only.stt_engines.capabilities(),
                SttCapabilities {
                    active_engine: "cohere".into(),
                    engines: vec![
                        entry("whisper", "", false, false, false),
                        entry("cohere", "cohere-transcribe-2.0-nano", true, true, true),
                    ],
                }
            );
            assert_eq!(
                cohere_only.stt_engines.model_listing(),
                vec![(
                    "cohere-transcribe-2.0-nano".to_string(),
                    "cohere".to_string()
                )]
            );
            assert_eq!(
                block_on_route(&cohere_only.stt_engines, LocalSttEngine::Whisper).unwrap_err(),
                SttRouteError::Unavailable
            );

            // Dual host: both installed, only the host's own is active.
            let mut dual = base();
            dual.secondary_engine = Some(SecondaryEngine::Whisper {
                model_path: PathBuf::from("/models/ggml-base.bin"),
            });
            dual.cohere_server_binary = Some((binary, 9, "synthetic".into()));
            dual.whisper_model_path = PathBuf::from("/models/cohere-transcribe-2.0-nano");
            let dual = SharingService::new(dual).unwrap();
            assert_eq!(
                dual.stt_engines.capabilities(),
                SttCapabilities {
                    active_engine: "cohere".into(),
                    engines: vec![
                        entry("whisper", "base", true, false, false),
                        entry("cohere", "cohere-transcribe-2.0-nano", true, true, true),
                    ],
                }
            );
            assert_eq!(
                dual.stt_engines.model_listing(),
                vec![
                    (
                        "cohere-transcribe-2.0-nano".to_string(),
                        "cohere".to_string()
                    ),
                    ("base".to_string(), "whisper.cpp".to_string()),
                ]
            );
            let primary = block_on_route(&dual.stt_engines, LocalSttEngine::Cohere).unwrap();
            assert_eq!(primary.engine, "cohere");
            assert!(
                primary.in_flight.is_none(),
                "the host's own engine is never pinned"
            );
        }

        fn block_on_route(
            router: &SttEngineRouter,
            requested: LocalSttEngine,
        ) -> Result<crate::auth_proxy::SttRoute, SttRouteError> {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(router.route(Some(requested)))
        }

        /// The router is wired into the STT proxy only — the AI proxies keep
        /// their plain pass-through config.
        #[test]
        fn only_the_whisper_proxy_routes_by_engine() {
            let dir = tempdir().unwrap();
            let mut c = cfg_with_tokens_at(dir.path().join("tokens.db"), [0u8; 32], "k");
            c.secondary_engine = Some(SecondaryEngine::Whisper {
                model_path: PathBuf::from("/models/ggml-base.bin"),
            });
            let svc = SharingService::new(c).unwrap();
            let whisper = svc
                .proxy_config_for(UpstreamKind::Whisper, "http://127.0.0.1:8080")
                .unwrap();
            assert!(whisper.stt_router.is_some());
            assert!(
                svc.proxy_config_for(UpstreamKind::Ollama, "http://127.0.0.1:11434")
                    .unwrap()
                    .stt_router
                    .is_none()
            );
        }

        /// A Cohere secondary whose fake server spends `model` milliseconds
        /// "loading" before it serves — long enough that a test can act while
        /// the start is still in flight, whatever the scheduler does.
        fn slow_cohere_secondary(dir: &Path, model: &str) -> SecondaryEngine {
            let binary = dir.join("transcribe-server");
            SecondaryEngine::Cohere {
                server: (
                    binary.clone(),
                    std::fs::metadata(&binary).expect("binary size").len(),
                    medical_core::net::file_sha256(&binary).expect("binary hash"),
                ),
                model_path: model.into(),
            }
        }

        /// A Cohere secondary whose fake server NEVER serves: the start can
        /// only end by being abandoned or stopped, never by succeeding.
        fn never_cohere_secondary(dir: &Path) -> SecondaryEngine {
            slow_cohere_secondary(dir, "never")
        }

        /// Poll (bounded) until the fake server on `port` has recorded its
        /// spawn — it does so at process start, before any "loading" time.
        async fn wait_for_spawn(dir: &Path, port: u16) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while spawns(dir, port).is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the cold start never spawned a child"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        /// Poll (bounded) until `count` requesters are registered as waiting
        /// on the secondary — the state that keeps a cold start alive.
        async fn wait_for_interested(router: &Arc<SttEngineRouter>, count: usize) {
            let secondary = router.secondary.as_ref().expect("secondary");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while secondary.state().interested != count {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} requesters never registered ({} are)",
                    count,
                    secondary.state().interested
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }

        /// A requester that goes away mid cold start (client disconnect,
        /// aborted proxy task) takes its interest with it: the start is
        /// abandoned and the child reaped — never left running for nobody,
        /// never left half-tracked — and the next request starts afresh.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_requester_that_leaves_mid_cold_start_gets_the_child_reaped_and_the_next_one_succeeds()
         {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            // 1.5 s of "loading": the requester below leaves while the start
            // is provably still in flight.
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                slow_cohere_secondary(dir.path(), "1500"),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);

            let leaver = tokio::spawn({
                let router = Arc::clone(&router);
                async move { router.route(Some(LocalSttEngine::Cohere)).await.map(|_| ()) }
            });
            wait_for_spawn(dir.path(), secondary_port).await;
            let abandoned = spawns(dir.path(), secondary_port)[0];
            leaver.abort();
            let _ = leaver.await;

            wait_down(secondary_port).await;
            // The child nobody is waiting for is reaped.
            wait_reaped(abandoned).await;
            assert!(!router.capabilities().engines[1].running);

            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("the next request cold-starts a fresh child");
            wait_ready(secondary_port).await;
            assert_eq!(spawns(dir.path(), secondary_port).len(), 2);
            drop(route);
            svc.stop().await.unwrap();
            wait_down(secondary_port).await;
        }

        /// One of two waiting rooms disconnecting must not abandon the start
        /// the other room is still waiting for; only when the LAST room
        /// leaves is it abandoned and its child reaped.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_requester_leaving_while_another_still_waits_keeps_the_one_start() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            // Never serves: the start cannot complete, so who is still
            // waiting for it is the only thing that decides its fate.
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                never_cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);

            let leaver = tokio::spawn({
                let router = Arc::clone(&router);
                async move { router.route(Some(LocalSttEngine::Cohere)).await.map(|_| ()) }
            });
            let waiter = tokio::spawn({
                let router = Arc::clone(&router);
                async move { router.route(Some(LocalSttEngine::Cohere)).await.map(|_| ()) }
            });
            wait_for_interested(&router, 2).await;
            wait_for_spawn(dir.path(), secondary_port).await;
            let child = spawns(dir.path(), secondary_port)[0];

            leaver.abort();
            let _ = leaver.await;
            // The room that stayed keeps the start alive.
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            assert!(
                alive(child),
                "a start somebody still waits for is not abandoned"
            );
            assert!(!waiter.is_finished());

            // The last room leaves too: now it is abandoned and reaped.
            waiter.abort();
            let _ = waiter.await;
            wait_reaped(child).await;
            svc.stop().await.unwrap();
        }

        /// `stop()` during a cold start that will never finish (the child
        /// never serves) must not wait out the 60 s start deadline: it
        /// abandons the start, reaps the child, and returns promptly.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn stop_during_a_cold_start_returns_promptly_and_reaps() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                never_cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);

            let requester = tokio::spawn({
                let router = Arc::clone(&router);
                async move { router.route(Some(LocalSttEngine::Cohere)).await }
            });
            wait_for_spawn(dir.path(), secondary_port).await;
            let child = spawns(dir.path(), secondary_port)[0];

            tokio::time::timeout(std::time::Duration::from_secs(10), svc.stop())
                .await
                .expect("stop() must not wait out the start deadline")
                .expect("stop succeeds");

            // The half-started child is reaped with the service.
            wait_reaped(child).await;
            let outcome = requester.await;
            assert!(
                matches!(outcome, Ok(Err(SttRouteError::StartFailed))),
                "the abandoned reservation reports a failed start: {outcome:?}"
            );
        }

        /// The service owns its tasks and both engines: dropping it without
        /// `stop()` must not leave the idle sweeper or an engine's child
        /// behind.
        #[tokio::test]
        async fn dropping_the_service_reaps_the_secondary_and_stops_its_tasks() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);
            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            wait_ready(secondary_port).await;
            let pid = spawns(dir.path(), secondary_port)[0];
            drop(route);
            // Registered the way `start_with_gate` registers it.
            svc.handles.lock().await.push(router.spawn_idle_sweeper());
            assert!(
                Arc::strong_count(&router) > 1,
                "the sweeper holds the router"
            );

            drop(svc);

            wait_down(secondary_port).await;
            wait_reaped(pid).await;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while Arc::strong_count(&router) != 1 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "a task outlived the service that owned it ({} holders)",
                    Arc::strong_count(&router)
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }

        /// A start that finishes when NOBODY is waiting for it any more must
        /// not leave the engine loaded: the requester can leave between the
        /// start's last "still waiting?" check and its success — during the
        /// readiness probe, or right before the engine is marked running.
        #[tokio::test]
        async fn a_start_that_finishes_with_nobody_waiting_is_reaped() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);
            let engine = Arc::clone(router.secondary.as_ref().expect("secondary"));

            // Reserved with no requester interested in it at all — the state
            // a cancelled requester leaves behind.
            let outcome = engine.acquire().await;

            assert!(
                matches!(outcome, Err(SttRouteError::StartFailed)),
                "nobody is waiting: {outcome:?}"
            );
            // The child can be killed before it even records its own spawn,
            // so the port — not a spawn count — is the oracle.
            wait_down(secondary_port).await;
            for pid in spawns(dir.path(), secondary_port) {
                wait_reaped(pid).await;
            }
            assert!(!router.capabilities().engines[1].running);
            svc.stop().await.unwrap();
        }

        /// Inventory is not the last word. If the cached binary stops matching
        /// the manifest while sharing keeps running, a lazy request must
        /// refuse: a client's request must never make this host replace or
        /// download a binary — not even towards the 60 s deadline.
        #[tokio::test]
        async fn a_whisper_secondary_whose_binary_is_no_longer_current_refuses_instead_of_downloading()
         {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let cohere = dir.path().join("transcribe-server");
            let mut c = config(
                dir.path(),
                primary_port,
                secondary_port,
                SecondaryEngine::Whisper {
                    model_path: "ready".into(),
                },
            );
            // A Cohere host whose lazy secondary is Whisper.
            c.cohere_server_binary = Some((
                cohere.clone(),
                std::fs::metadata(&cohere).expect("binary size").len(),
                medical_core::net::file_sha256(&cohere).expect("binary hash"),
            ));
            // Inventory saw a binary cached for the CURRENT manifest.
            let svc = SharingService::new(c).unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);
            let whisper_bin = dir.path().join("whisper-server");
            let marker = dir.path().join(".whisper-manifest-version");

            // The manifest moves on while sharing keeps running.
            std::fs::write(&marker, "a-newer-manifest").unwrap();

            let started = std::time::Instant::now();
            let err = router
                .route(Some(LocalSttEngine::Whisper))
                .await
                .expect_err("an unprepared secondary must not be started");
            assert!(matches!(err, SttRouteError::StartFailed), "{err:?}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "refused at once — not after a download or the start deadline"
            );
            assert!(
                spawns(dir.path(), secondary_port).is_empty(),
                "nothing was started"
            );
            // Nothing was replaced or removed on a client's behalf.
            assert!(whisper_bin.exists(), "the cached binary is untouched");
            assert_eq!(
                std::fs::read_to_string(&marker).unwrap(),
                "a-newer-manifest"
            );
            svc.stop().await.unwrap();
        }

        /// Dropping the service without `stop()` — with the runtime still
        /// alive — must take BOTH engine children with it: the host's own
        /// (the primary supervisor) and the lazily served secondary.
        #[tokio::test]
        async fn dropping_the_service_reaps_both_engines_and_frees_their_ports() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);

            svc.whisper
                .start()
                .await
                .expect("the host's own engine starts");
            wait_ready(primary_port).await;
            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            wait_ready(secondary_port).await;
            let primary_pid = spawns(dir.path(), primary_port)[0];
            let secondary_pid = spawns(dir.path(), secondary_port)[0];
            drop(route);

            drop(svc);

            wait_down(primary_port).await;
            wait_down(secondary_port).await;
            // Both engine children are reaped with their service.
            wait_reaped(primary_pid).await;
            wait_reaped(secondary_pid).await;
        }

        /// The production shape: every real start installs the readiness
        /// watcher. With it installed, dropping the last EXTERNAL owner must
        /// still reach the service's Drop — both engine children reaped,
        /// both ports freed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn dropping_the_service_with_its_readiness_watcher_installed_reaps_both_engines() {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = Arc::new(
                SharingService::new(config(
                    dir.path(),
                    primary_port,
                    secondary_port,
                    cohere_secondary(dir.path()),
                ))
                .unwrap(),
            );
            let router = svc.stt_engines.clone();
            drop(reserved);
            svc.whisper
                .start()
                .await
                .expect("the host's own engine starts");
            wait_ready(primary_port).await;
            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("secondary route");
            wait_ready(secondary_port).await;
            let primary_pid = spawns(dir.path(), primary_port)[0];
            let secondary_pid = spawns(dir.path(), secondary_port)[0];
            drop(route);

            // Exactly what a production start installs.
            *svc.running.lock().await = true;
            svc.spawn_readiness_watcher(reqwest::Client::new());
            assert!(
                svc.watcher.lock().unwrap().is_some(),
                "the readiness watcher is installed"
            );

            drop(svc);

            wait_down(primary_port).await;
            wait_down(secondary_port).await;
            wait_reaped(primary_pid).await;
            wait_reaped(secondary_pid).await;
        }

        /// Drives a cold start to the pause point `at`, cancels its only
        /// requester THERE, lets the start continue, and asserts the engine
        /// was not kept for nobody.
        async fn requester_leaving_at(at: StartPause) {
            let Some((dir, _)) = fake_engine_binaries() else {
                return;
            };
            let _serial = serialized().await;
            let reserved = ReservedPort::new();
            let secondary_port = reserved.port();
            let primary_port = free_port();
            let svc = SharingService::new(config(
                dir.path(),
                primary_port,
                secondary_port,
                cohere_secondary(dir.path()),
            ))
            .unwrap();
            let router = svc.stt_engines.clone();
            drop(reserved);
            let secondary = Arc::clone(router.secondary.as_ref().expect("secondary"));
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *secondary.pause.lock().unwrap() = Some((at, entered.clone(), release.clone()));

            let requester = tokio::spawn({
                let router = Arc::clone(&router);
                async move { router.route(Some(LocalSttEngine::Cohere)).await }
            });
            wait_for_spawn(dir.path(), secondary_port).await;
            let child = spawns(dir.path(), secondary_port)[0];
            entered.notified().await;
            // The requester leaves after the start's last look.
            requester.abort();
            let _ = requester.await;
            release.notify_one();
            // The seam has done its job: later starts must not pause.
            *secondary.pause.lock().unwrap() = None;

            wait_reaped(child).await;
            assert!(
                !router.capabilities().engines[1].running,
                "an engine nobody is waiting for must not stay loaded"
            );

            // A later request is served by a fresh child.
            let route = router
                .route(Some(LocalSttEngine::Cohere))
                .await
                .expect("a later request succeeds");
            wait_ready(secondary_port).await;
            assert_eq!(spawns(dir.path(), secondary_port).len(), 2);
            drop(route);
            svc.stop().await.unwrap();
            wait_down(secondary_port).await;
        }

        /// The requester leaves while the readiness probe is in flight and
        /// the probe then succeeds: the answer must not override the leave.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_requester_leaving_while_the_readiness_probe_was_in_flight_is_still_reaped() {
            requester_leaving_at(StartPause::ProbeSucceeded).await;
        }

        /// The requester leaves between the start's final "still waiting?"
        /// check and the engine being marked running.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_requester_leaving_just_before_the_engine_is_marked_ready_is_still_reaped() {
            requester_leaving_at(StartPause::BeforeMarkedReady).await;
        }
    }

    #[tokio::test]
    async fn sharing_service_with_tls_dir_serves_pairing_over_pinned_https() {
        let dir = tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        let cfg = SharingConfig {
            friendly_name: "TLS Clinic Server".into(),
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [7u8; 32],
            tls_dir: Some(tls_dir.clone()),
            ..Default::default()
        };

        let svc = SharingService::new(cfg.clone()).expect("init TLS sharing service");
        let fp = svc
            .tls_fingerprint()
            .expect("TLS fingerprint must be present")
            .to_string();
        assert!(fp.starts_with(crate::tls::FINGERPRINT_PREFIX));
        let acceptor = svc.tls_acceptor().expect("TLS acceptor must be present");

        // Reloading a second SharingService against the same tls_dir keeps the exact fingerprint.
        let svc2 = SharingService::new(cfg).expect("reload TLS sharing service");
        assert_eq!(svc2.tls_fingerprint(), Some(fp.as_str()));

        // Serve the live pairing router over TLS on an ephemeral port and
        // verify /info, /pair/enroll, and loopback-gated /pair/clients all work
        // with a pinned client while a mismatched fingerprint is rejected.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = spawn_pairing_service(
            port,
            Ok(Some(listener)),
            svc.pairing_state(),
            svc.token_store(),
            svc.info.clone(),
            svc.defaults.clone(),
            svc.ai_capabilities.clone(),
            alive,
            Some(acceptor),
        )
        .await
        .expect("spawn TLS pairing service");

        let pinned =
            crate::tls::build_pinned_reqwest_client(&fp, Some(std::time::Duration::from_secs(5)))
                .expect("pinned client");
        let info_resp: serde_json::Value = pinned
            .get(format!("https://127.0.0.1:{port}/info"))
            .send()
            .await
            .expect("GET /info over TLS")
            .json()
            .await
            .expect("parse /info JSON");
        assert_eq!(info_resp["host"], "TLS Clinic Server");
        assert_eq!(info_resp["tls_fingerprint"], fp);

        // Enroll over HTTPS, then verify loopback-gated /pair/clients preserves ConnectInfo.
        let code = svc.pairing_state().issue_code().await;
        let enroll_resp: serde_json::Value = pinned
            .post(format!("https://127.0.0.1:{port}/pair/enroll"))
            .json(&serde_json::json!({ "code": code, "label": "tls-laptop" }))
            .send()
            .await
            .expect("POST /pair/enroll over TLS")
            .json()
            .await
            .expect("parse enroll JSON");
        assert!(enroll_resp["token"].as_str().is_some_and(|t| !t.is_empty()));

        let clients: serde_json::Value = pinned
            .get(format!("https://127.0.0.1:{port}/pair/clients"))
            .send()
            .await
            .expect("GET /pair/clients over TLS loopback")
            .json()
            .await
            .expect("parse clients JSON");
        assert_eq!(clients.as_array().map(Vec::len), Some(1));
        assert_eq!(clients[0]["label"], "tls-laptop");

        // Mismatched pin must fail the TLS handshake.
        let wrong_id = TlsIdentity::generate_ephemeral().unwrap();
        let wrong_client = crate::tls::build_pinned_reqwest_client(
            wrong_id.fingerprint(),
            Some(std::time::Duration::from_secs(5)),
        )
        .unwrap();
        assert!(
            wrong_client
                .get(format!("https://127.0.0.1:{port}/info"))
                .send()
                .await
                .is_err(),
            "mismatched fingerprint must be rejected on pairing port"
        );

        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn cleanup_partial_start_aborts_handles_stops_mdns_and_clears_proxy_bound() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = SharingConfig {
            friendly_name: "Cleanup Test".into(),
            token_store_path: dir.path().join("tokens.db"),
            token_store_key: [9u8; 32],
            binary_dir: dir.path().join("bin"),
            whisper_model_path: dir.path().join("model.bin"),
            whisper_internal_port: 18080,
            whisper_proxy_port: 18081,
            ollama_proxy_port: 18435,
            pairing_port: 18436,
            vocab_port: 18437,
            ..Default::default()
        };
        let svc = SharingService::new(cfg).expect("service");

        // Seed partial-start artifacts: a live background task, an mDNS
        // advertiser, and a `proxy_bound = true` readiness entry.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped_clone = Arc::clone(&dropped);
        let dummy = tokio::spawn(async move {
            struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _flag = DropFlag(dropped_clone);
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        svc.handles.lock().await.push(dummy);

        let mdns = MdnsAdvertiser::start("partial-cleanup", &ServerPorts::default(), "0.1.0", None)
            .expect("mdns");
        *svc.mdns.lock().await = Some(mdns);
        {
            let mut r = svc.readiness.write().await;
            if let Some(e) = r.get_mut(&UpstreamKind::Ollama) {
                e.proxy_bound = true;
            }
        }

        svc.cleanup_partial_start().await;

        assert!(
            svc.handles.lock().await.is_empty(),
            "cleanup_partial_start must drain all spawned handles"
        );
        assert!(
            dropped.load(std::sync::atomic::Ordering::SeqCst),
            "cleanup_partial_start must abort and await spawned tasks"
        );
        assert!(
            svc.mdns.lock().await.is_none(),
            "cleanup_partial_start must take and stop mDNS"
        );
        assert!(
            !svc.readiness.read().await.values().any(|s| s.proxy_bound),
            "cleanup_partial_start must clear proxy_bound flags"
        );
    }
}
