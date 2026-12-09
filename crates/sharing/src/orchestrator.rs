//! Orchestrator -- the public face of the sharing layer.
//!
//! Owns the auth proxy (Ollama route), auth proxy (whisper route), mDNS
//! advertiser, pairing service, and whisper-cpp supervisor. `start()` boots
//! all enabled subsystems with synchronous port binding (so conflicts surface
//! immediately); `stop()` tears them down cleanly.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::SharingError;
use crate::auth_proxy::{
    ProxyConfig, bind_proxy_listener, spawn_auth_proxy, spawn_auth_proxy_on_listener,
};
use crate::mdns::{MdnsAdvertiser, ServerPorts};
use crate::pairing::PairingState;
use crate::token_store::TokenStore;
use crate::upstream::{UpstreamKind, UpstreamTarget, probe_ready, probe_with_backoff};
use crate::whisper_supervisor::WhisperSupervisor;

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
            .finish()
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
    /// Per-upstream readiness cache. Drives honest `status()`.
    readiness: tokio::sync::RwLock<ReadinessState>,
    /// Live snapshot served by `GET :11436/info`. Behind `Arc` so it can be
    /// cloned into the spawned pairing task (Tailscale discovery path).
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    /// Live `/pair/enroll` advertisement: the host's clinical LLM. Behind an
    /// `Arc` like `info`, so the pairing task serves a refreshed value
    /// without a restart.
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    /// Watch channel: a new `ReadinessState` is sent whenever the ready set
    /// changes. The Tauri layer forwards changes to a frontend event.
    readiness_tx: tokio::sync::watch::Sender<ReadinessState>,
    /// Honest pairing-server liveness: set when the pairing HTTP task is
    /// spawned, cleared when its serve loop exits (crash or abort). Drives
    /// `SharingStatus::pairing_ok` — previously a plain mirror of `running`
    /// that reported a dead pairing server as healthy.
    pairing_alive: Arc<std::sync::atomic::AtomicBool>,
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
        #[cfg(test)]
        if let Some(listener) = self.test_listener(config.listen_port)? {
            return spawn_auth_proxy_on_listener(listener, config, self.store.clone()).await;
        }
        spawn_auth_proxy(config, self.store.clone()).await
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
        };
        let (readiness_tx, _rx) = tokio::sync::watch::channel(readiness.clone());
        let defaults = Arc::new(tokio::sync::RwLock::new(config.defaults.clone()));
        Ok(Self {
            config,
            store,
            pairing,
            whisper,
            mdns: Mutex::new(None),
            handles: Mutex::new(Vec::new()),
            running: Mutex::new(false),
            watcher: std::sync::Mutex::new(None),
            watcher_stop: tokio::sync::watch::channel(false).0,
            watcher_pass: Mutex::new(()),
            #[cfg(test)]
            before_watcher_bind: std::sync::Mutex::new(None),
            starting: Mutex::new(false),
            readiness: tokio::sync::RwLock::new(readiness),
            info: Arc::new(tokio::sync::RwLock::new(info)),
            defaults,
            readiness_tx,
            pairing_alive: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            test_listeners: HashMap::new(),
        })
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
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(3))
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .map_err(|e| SharingError::AuthProxy(e.to_string()))?;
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
                // Clean up the whisper child we started in step 2.
                let _ = self.whisper.stop().await;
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
        let mdns = match MdnsAdvertiser::start(
            &self.config.friendly_name,
            &self.info.read().await.ports,
            &self.config.version,
            // Best-effort: if Tailscale isn't up yet, the TXT property is
            // omitted and the watcher's update_ports re-advertise will add
            // it once rebuild_info_snapshot resolves the name.
            self.info.read().await.tailscale.as_deref(),
        ) {
            Ok(m) => m,
            Err(e) => {
                let _ = self.whisper.stop().await;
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
            pairing_alive,
        )
        .await
        {
            Ok(h) => h,
            Err(e) => {
                let _ = self.whisper.stop().await;
                return Err(e);
            }
        };
        self.handles.lock().await.push(h3);

        // Flip running only at the very end (brief lock).
        *self.running.lock().await = true;
        Ok(())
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
            let h = spawn_auth_proxy_on_listener(listener, proxy_cfg, self.store.clone()).await?;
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
        let mut info = self.info.write().await;
        info.ports.lmstudio = lmstudio_port;
        info.ports.omlx = omlx_port;

        // One-shot Tailscale DNS discovery: the name doesn't change for the
        // app's lifetime, so only look it up while it's still unknown. This
        // runs on the first rebuild (right after start) and retries on
        // subsequent watcher passes until it resolves (e.g. Tailscale
        // finishes coming up shortly after the app launches).
        if info.tailscale.is_none() {
            let result = crate::tailscale::self_dns_name().await;
            if let Some(ref name) = result {
                tracing::info!(tailscale = %name, "sharing: discovered Tailscale DNS name");
            }
            info.tailscale = result;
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
        let svc = Arc::clone(self);
        *slot = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.changed() => break,
                    _ = interval.tick() => {}
                }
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
        Some(ProxyConfig {
            listen_port: proxy_port,
            backend_url: backend_url.to_string(),
            path_prefix: "/".to_string(),
            inject_api_key,
            synthetic_models,
            stt_engine: (kind == UpstreamKind::Whisper).then(|| self.stt_engine().to_string()),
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
            if !st.configured {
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
            self.whisper.stop().await;
            for h in self.handles.lock().await.drain(..) {
                h.abort();
                let _ = h.await;
            }
            return Ok(());
        }
        if let Some(m) = self.mdns.lock().await.take() {
            m.stop();
        }
        self.whisper.stop().await;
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
            ollama_ok: running && ollama.last_probe_ok,
            whisper_ok: running && whisper.last_probe_ok,
            stt_engine: self.stt_engine().into(),
            stt_model: whisper_model_label(&self.config.whisper_model_path),
            lmstudio_ok: running && lmstudio.configured && lmstudio.last_probe_ok,
            omlx_ok: running && omlx.configured && omlx.last_probe_ok,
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
}

/// Build the pairing HTTP service's router: `/pair/enroll`, the loopback-only
/// `/pair/clients` + `/pair/revoke/{id}` admin routes, the public `/info`
/// snapshot, and the bearer-gated `/ports`.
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
    use axum::{
        Json, Router,
        extract::{ConnectInfo, State},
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
        failures: Arc<std::sync::Mutex<medical_security::rate_limiter::RateLimiter>>,
        validators: Arc<tokio::sync::Semaphore>,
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
    ) -> Result<Json<EnrollResp>, axum::http::StatusCode> {
        let token = st
            .pairing
            .enroll(&req.code, &req.label)
            .await
            .map_err(|_| axum::http::StatusCode::UNAUTHORIZED)?;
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
    ) -> Result<Json<Vec<ClientView>>, axum::http::StatusCode> {
        if !addr.ip().is_loopback() {
            return Err(axum::http::StatusCode::FORBIDDEN);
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
    ) -> axum::http::StatusCode {
        if !addr.ip().is_loopback() {
            return axum::http::StatusCode::FORBIDDEN;
        }
        match st.store.revoke(id) {
            Ok(_) => axum::http::StatusCode::NO_CONTENT,
            Err(_) => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Public discovery: serves the live /info snapshot so Tailscale clients
    /// polling it see newly-ready upstreams (e.g. LM Studio) without a
    /// Stop+Start. Same shape mDNS broadcasts. No secrets, no codes.
    async fn info_handler(State(st): State<St>) -> Json<InfoSnapshot> {
        Json(st.info.read().await.clone())
    }

    async fn ports_handler(
        State(st): State<St>,
        headers: axum::http::HeaderMap,
    ) -> Result<Json<ServerPorts>, axum::http::StatusCode> {
        use axum::http::StatusCode;
        let failed = |st: &St| -> StatusCode {
            match st.failures.lock() {
                Ok(mut limiter) => {
                    if limiter.try_acquire() {
                        StatusCode::UNAUTHORIZED
                    } else {
                        StatusCode::TOO_MANY_REQUESTS
                    }
                }
                Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
            }
        };
        let bearer = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .filter(|h| {
                !h.is_empty()
                    && h.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-._~+/=".contains(&c))
            });
        let Some(bearer) = bearer else {
            return Err(failed(&st));
        };
        let token = bearer.to_string();
        let permit = st
            .validators
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let store = st.store.clone();
        let valid = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            store.validate(&token)
        })
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        match valid {
            Ok(Some(_)) => Ok(Json(st.info.read().await.ports.clone())),
            Ok(None) => Err(failed(&st)),
            Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }

    let st = St {
        pairing,
        store,
        info,
        defaults,
        failures: Arc::new(std::sync::Mutex::new(
            medical_security::rate_limiter::RateLimiter::new(30),
        )),
        validators: Arc::new(tokio::sync::Semaphore::new(8)),
    };
    Router::new()
        .route("/pair/enroll", post(enroll))
        .route("/pair/clients", get(list_clients))
        .route("/pair/revoke/{id}", post(revoke))
        .route("/info", get(info_handler))
        .route("/ports", get(ports_handler))
        .with_state(st)
}

async fn spawn_pairing_service(
    port: u16,
    #[cfg(test)] reserved: crate::Result<Option<tokio::net::TcpListener>>,
    pairing: Arc<PairingState>,
    store: Arc<TokenStore>,
    info: Arc<tokio::sync::RwLock<InfoSnapshot>>,
    defaults: Arc<tokio::sync::RwLock<ServerDefaults>>,
    alive: Arc<std::sync::atomic::AtomicBool>,
) -> crate::Result<tokio::task::JoinHandle<()>> {
    use std::net::SocketAddr;

    let app = build_pairing_router(pairing, store, info, defaults);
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

    Ok(tokio::spawn(async move {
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
    }))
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
        };
        let body = post_enroll(&app, &pairing).await;
        assert_eq!(body["default_ai_provider"], "ollama");
        assert_eq!(body["default_ai_model"], "llama3");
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
            store.break_validation_for_test();
            let response = app.oneshot(valid()).await.unwrap();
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
            r.get_mut(&UpstreamKind::Ollama).unwrap().last_probe_ok = true;
            r.get_mut(&UpstreamKind::Whisper).unwrap().last_probe_ok = true;
            r.get_mut(&UpstreamKind::LmStudio).unwrap().last_probe_ok = false;
            r.get_mut(&UpstreamKind::Omlx).unwrap().last_probe_ok = true;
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

        let dir = tempdir().unwrap();
        let mut ports = TestPorts::default();
        // Free ephemeral loopback port: whisper_supervisor::start() performs a
        // fail-closed bind check on 127.0.0.1:port (which collides with a
        // non-listening 0.0.0.0 socket on Linux), while the missing model path
        // keeps whisper-server unready.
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
            binary_dir: PathBuf::from("/tmp"),
            whisper_model_path: dir.path().join("missing-model.bin"),
            whisper_internal_api_key: "k".into(),
            version: "9.9.9".into(),
            defaults: ServerDefaults::default(),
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
        // supervisor. But start_with_gate treats a whisper spawn failure as
        // fatal (Err before the gate runs), and CI runners have no cached
        // whisper-server binary in binary_dir (/tmp) — start() then returns
        // WhisperSupervisor('io: No such file or directory (os error 2)') and
        // this test panics for a reason unrelated to what it asserts. Skip
        // gracefully when the binary is absent (name mirrors
        // WhisperSupervisor::binary_name_for_platform).
        let binary_name = if cfg!(target_os = "windows") {
            "whisper-server.exe"
        } else {
            "whisper-server"
        };
        let binary_path = PathBuf::from("/tmp").join(binary_name);
        if !binary_path.exists() {
            eprintln!(
                "skipping: whisper binary not cached at {} — gate test needs \
                 a spawnable whisper-server (absent on CI runners)",
                binary_path.display()
            );
            return;
        }
        let mut ports = TestPorts::default();
        let whisper_proxy = ports.listener_port();
        let pairing = ports.listener_port();
        // Free ephemeral loopback port so whisper_supervisor::start()'s
        // fail-closed bind check passes on Linux while the missing model keeps
        // whisper unready → proxy must NOT be bound and must be omitted from /info.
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
            binary_dir: PathBuf::from("/tmp"),
            whisper_model_path: dir.path().join("missing-model.bin"),
            whisper_internal_api_key: "k".into(),
            version: "9.9.9".into(),
            defaults: ServerDefaults::default(),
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
}
