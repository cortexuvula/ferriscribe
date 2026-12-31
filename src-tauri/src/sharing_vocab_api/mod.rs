//! Server-canonical sync APIs for paired clients (vocabulary, context
//! templates, per-user spellcheck dictionary, condition chips, clinical
//! content sync, and mobile endpoints). Lives on the office server alongside
//! the sharing service. Bearer-validated once per request via
//! `require_bearer_auth` against the same `TokenStore` the auth proxy uses,
//! so any client whose pairing has been revoked is rejected here too.
//!
//! PHI-bearing routes (`/v1/content/*`, `/v1/recordings/*`, `/v1/jobs/*`)
//! additionally enforce a Tailscale/loopback-only peer-IP gate so a clinic
//! LAN client cannot bypass `ContentRemote`'s Tailscale transport restriction.
//!
//! Routes:
//!   /v1/vocabulary
//!     GET    /                       — list (or by ?category=)
//!     GET    /count                  — (total, enabled)
//!     POST   /                       — insert
//!     PUT    /:id                    — replace by uuid
//!     DELETE /:id                    — delete one
//!     DELETE /                       — delete all
//!   /v1/context-templates
//!     GET    /                       — list (sorted by name)
//!     POST   /upsert                 — { name, body }
//!     POST   /rename                 — { old_name, new_name }
//!     POST   /delete                 — { name }
//!   /v1/user-dictionary
//!     GET    /                       — list all words
//!     POST   /                       — add word { word }
//!     DELETE /{word}                 — remove word
//!     POST   /sync                   — two-way merge (client → server)
//!     POST   /sync-full              — full-fidelity merge (entries incl. tombstones)
//!     GET    /events                 — SSE change notifications
//!   /v1/condition-chips
//!     GET    /                       — list ALL chips incl. tombstones
//!                                     (clients merge via merge_incoming)
//!     POST   /sync                   — two-way merge (client → server)
//!
//! Wire formats reuse the existing `VocabularyEntry` and `ContextTemplate`
//! serde definitions, so clients deserialize directly into the same types
//! used for the local DB. The dictionary uses `Vec<String>` (list) and
//! `bool` (add/remove outcome).
//!
//! Vocabulary and context templates carry no patient content. Dictionary
//! words MAY include patient-context-specific terms a clinician added,
//! so the dictionary handlers log only word lengths, counts, error kinds,
//! and boolean outcomes — never the word value. Note that the legacy
//! `DELETE /v1/user-dictionary/{word}` route carries the word in its path
//! segment, so raw request paths must NOT be logged on dictionary routes.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use medical_db::Database;
use medical_sharing::token_store::TokenStore;
use tauri::{AppHandle, Manager};
use tracing::{info, warn};

pub(super) mod audio;
pub(super) mod condition_chips;
pub(super) mod content_sync;
pub(super) mod context_templates;
pub(super) mod mobile;
pub(super) mod user_dictionary;
pub(super) mod vocabulary;

#[cfg(test)]
mod route_tests;

/// Internal Axum state shared across all vocab/template/dictionary route
/// handlers. Holds the database and token store needed to validate bearer
/// tokens and read/write data.
pub(super) struct ApiState<R: tauri::Runtime> {
    pub(super) db: Arc<Database>,
    pub(super) edit_coordinator: Arc<crate::edit_coordinator::EditCoordinator>,
    pub(super) tokens: Arc<TokenStore>,
    /// Broadcasts `()` whenever condition chips change on the server so SSE
    /// subscribers can push realtime notifications to their clients.
    pub(super) chips_changed_tx: tokio::sync::broadcast::Sender<()>,
    /// Broadcasts `()` whenever the user dictionary changes on the server so
    /// SSE subscribers can push realtime notifications to their clients.
    pub(super) dict_changed_tx: tokio::sync::broadcast::Sender<()>,
    /// Broadcasts a recording ID (or `"*"` for all) whenever content-sync
    /// push merges new data, so SSE subscribers can refresh in near-realtime.
    pub(super) content_changed_tx: tokio::sync::broadcast::Sender<String>,
    /// App data dir; used to resolve the recordings directory for audio
    /// upload/download.
    pub(super) data_dir: PathBuf,
    /// Tauri app handle for emitting events to THIS machine's own frontend.
    /// When a remote client pushes recordings into the server's DB, the
    /// server's webview would otherwise never learn about the new rows
    /// (the SSE channel only notifies *other* clients). We emit a
    /// `recording-updated` Tauri event per changed ID so the server's own
    /// Recordings view reloads — mirroring what the client does on pull.
    pub(super) app_handle: tauri::AppHandle<R>,
    /// Serializes content-sync / condition-chip / context-template merges to
    /// prevent concurrent read-modify-write races when multiple clients push
    /// simultaneously. Held across the `spawn_blocking` merge call in the push
    /// handler. Wrapped in an `Arc` so `Clone` shares the same lock.
    pub(super) merge_lock: Arc<tokio::sync::Mutex<()>>,
    /// Dedicated lock serializing `/v1/user-dictionary/sync*` merges so heavy
    /// clinical `content_sync` pushes never stall spellcheck dictionary syncs.
    pub(super) dict_merge_lock: Arc<tokio::sync::Mutex<()>>,
    /// Bounds failed-token attempts BEFORE uncached SQLite bearer validation
    /// (#30): unknown/missing bearer tokens are admitted through a pre-validation
    /// guard; active tokens bypass the guard via `TokenStore::has_active_token_hash`.
    pub(super) fail_limiter: Arc<medical_security::rate_limiter::AuthAdmissionGuard>,
    /// In-memory processing-job registry for the mobile API's
    /// `/v1/jobs/*` routes. Fed by the pipeline/generation Tauri events
    /// (see `mobile::attach_event_forwarders`); snapshots are ephemeral.
    pub(super) jobs: Arc<mobile::JobRegistry>,
}

// Manual Clone: the derive would add a spurious `R: Clone` bound (Runtime
// isn't Clone) and axum's Handler requires state: Clone for R: Runtime.
impl<R: tauri::Runtime> Clone for ApiState<R> {
    fn clone(&self) -> Self {
        Self {
            db: Arc::clone(&self.db),
            edit_coordinator: Arc::clone(&self.edit_coordinator),
            tokens: Arc::clone(&self.tokens),
            chips_changed_tx: self.chips_changed_tx.clone(),
            dict_changed_tx: self.dict_changed_tx.clone(),
            content_changed_tx: self.content_changed_tx.clone(),
            data_dir: self.data_dir.clone(),
            app_handle: self.app_handle.clone(),
            merge_lock: Arc::clone(&self.merge_lock),
            dict_merge_lock: Arc::clone(&self.dict_merge_lock),
            fail_limiter: Arc::clone(&self.fail_limiter),
            jobs: Arc::clone(&self.jobs),
        }
    }
}

/// Lightweight cloneable notifier held on [`VocabApiHandle`] so server-local
/// mutations (recordings, edits, condition chips, user dictionary) can
/// broadcast SSE `changed` notifications to paired clients immediately after
/// committing to SQLite.
#[derive(Clone)]
pub(crate) struct SharingChangeNotifier {
    content_changed_tx: tokio::sync::broadcast::Sender<String>,
    chips_changed_tx: tokio::sync::broadcast::Sender<()>,
    dict_changed_tx: tokio::sync::broadcast::Sender<()>,
}

impl SharingChangeNotifier {
    pub(crate) fn notify_content_changed(&self, recording_id: &str) {
        let _ = self.content_changed_tx.send(recording_id.to_string());
    }

    pub(crate) fn notify_chips_changed(&self) {
        let _ = self.chips_changed_tx.send(());
    }

    pub(crate) fn notify_dict_changed(&self) {
        let _ = self.dict_changed_tx.send(());
    }
}

/// A running vocab API server: the serve task plus the mobile
/// job-registry event forwarders registered for it.
///
/// Aborting `server` alone is NOT enough — `detach` MUST also be called
/// when sharing stops, or the forwarders leak (they hold the `JobRegistry`
/// and fire on every progress event until the app exits; each stop→start
/// cycle adds two more).
pub(crate) struct VocabApiHandle {
    pub(crate) server: tokio::task::JoinHandle<()>,
    /// Broadcast handle for server-local mutations to wake paired SSE clients.
    pub(crate) notifier: SharingChangeNotifier,
    /// Unlistens the event forwarders; self-contained (captures the app
    /// handle), so the stop path needs no `AppHandle` of its own.
    pub(crate) detach: Box<dyn FnOnce() + Send + Sync>,
}

/// Spawn the vocab/templates/dictionary HTTP API server on `0.0.0.0:{port}`.
///
/// Kept as a backward-compatible plaintext wrapper over [`spawn_with_tls`] for
/// existing example/test harnesses (e.g. `a2993_dispatch_cases.rs.inc`). Live
/// Office Server starts call [`spawn_with_tls`] with the server's TLS acceptor.
#[allow(dead_code)]
pub async fn spawn(
    db: Arc<Database>,
    tokens: Arc<TokenStore>,
    port: u16,
    data_dir: PathBuf,
    app_handle: AppHandle,
) -> Result<VocabApiHandle, medical_core::error::AppError> {
    spawn_with_tls(db, tokens, port, data_dir, app_handle, None).await
}

/// Like [`spawn`], with an optional [`medical_sharing::tls::TlsAcceptor`].
///
/// When `tls` is `Some`, the vocab/sync/mobile API terminates TLS on
/// `0.0.0.0:{port}` using [`medical_sharing::tls::TlsListener`]; when `None`,
/// it serves plaintext HTTP (preserving backward-compatible test/harness calls).
pub async fn spawn_with_tls(
    db: Arc<Database>,
    tokens: Arc<TokenStore>,
    port: u16,
    data_dir: PathBuf,
    app_handle: AppHandle,
    tls: Option<medical_sharing::tls::TlsAcceptor>,
) -> Result<VocabApiHandle, medical_core::error::AppError> {
    let (chips_changed_tx, _) = tokio::sync::broadcast::channel::<()>(16);
    let (dict_changed_tx, _) = tokio::sync::broadcast::channel::<()>(16);
    let (content_changed_tx, _) = tokio::sync::broadcast::channel::<String>(32);
    let notifier = SharingChangeNotifier {
        content_changed_tx: content_changed_tx.clone(),
        chips_changed_tx: chips_changed_tx.clone(),
        dict_changed_tx: dict_changed_tx.clone(),
    };
    let jobs = Arc::new(mobile::JobRegistry::new());
    let edit_coordinator = app_handle
        .try_state::<crate::state::AppState>()
        .map(|state| Arc::clone(&state.edit_coordinator))
        .ok_or_else(|| {
            medical_core::error::AppError::Other(
                "mobile API requires the application edit coordinator".into(),
            )
        })?;
    let edit_coordinator_for_hook = Arc::clone(&edit_coordinator);
    let state = ApiState {
        db,
        edit_coordinator,
        tokens,
        chips_changed_tx,
        dict_changed_tx,
        content_changed_tx,
        data_dir,
        app_handle: app_handle.clone(),
        merge_lock: Arc::new(tokio::sync::Mutex::new(())),
        dict_merge_lock: Arc::new(tokio::sync::Mutex::new(())),
        fail_limiter: Arc::new(medical_security::rate_limiter::AuthAdmissionGuard::new(5)),
        jobs: Arc::clone(&jobs),
    };
    // The generate route dispatches into generation commands that are typed
    // AppHandle<Wry>; merge it on the concrete runtime. `spawn`'s own
    // `app_handle: AppHandle` IS AppHandle<Wry> (default-runtime alias), so
    // `state` is already the Wry flavor — clone for the sub-router.
    // `/v1/recordings/{id}/generate/{doc_type}` is a PHI route and gets the
    // exact same peer-IP -> bearer-auth -> body-limit stack as `phi_routes`.
    let app = attach_generate_route(
        build_router(state.clone()),
        state.clone(),
        mobile::generate_route(state),
    );

    let addr: SocketAddr = format!("0.0.0.0:{port}")
        .parse()
        .map_err(|e: std::net::AddrParseError| format!("vocab_api bind addr parse: {e}"))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("vocab_api bind {addr}: {e}"))?;
    let tls_enabled = tls.is_some();
    let server = spawn_router_on_listener(listener, app, tls)?;
    // Bridge the desktop's pipeline/generation progress events into the
    // job registry so /v1/jobs reflects BOTH desktop- and HTTP-triggered
    // work under one vocabulary. Attached only AFTER the port is secured:
    // a failed bind returns Err with nothing holding the listener ids, so
    // attaching earlier would leak the forwarders on exactly that path.
    // The ids ride in the returned handle so the stop path can unlisten
    // them.
    let forwarders = mobile::attach_event_forwarders(&app_handle, &jobs);
    let hook_notifier = notifier.clone();
    edit_coordinator_for_hook.set_on_commit(Some(Arc::new(move |recording_id: &str| {
        hook_notifier.notify_content_changed(recording_id);
    })));
    let detach: Box<dyn FnOnce() + Send + Sync> = Box::new(move || {
        edit_coordinator_for_hook.set_on_commit(None);
        mobile::detach_event_forwarders(&app_handle, forwarders);
    });
    info!(port, tls = tls_enabled, "vocab API listening");
    Ok(VocabApiHandle {
        server,
        notifier,
        detach,
    })
}

/// Spawn `axum::serve` over `listener`, optionally terminating TLS when `tls`
/// is `Some`. Isolated to the accept loop so HTTP and HTTPS share the exact
/// same router and middleware stack, including `ConnectInfo<SocketAddr>` for
/// the PHI peer-IP middleware.
fn spawn_router_on_listener(
    listener: tokio::net::TcpListener,
    app: Router,
    tls: Option<medical_sharing::tls::TlsAcceptor>,
) -> Result<tokio::task::JoinHandle<()>, medical_core::error::AppError> {
    match tls {
        Some(acceptor) => {
            use axum::serve::ListenerExt as _;
            let tls_listener = medical_sharing::tls::TlsListener::new(listener, acceptor)
                .map_err(|e| format!("vocab_api tls listener: {e}"))?
                // Axum's blanket `Connected<IncomingStream<TapIo<L, F>>> for L::Addr`
                // enables `into_make_service_with_connect_info::<SocketAddr>()` on
                // custom `Listener` types without hitting orphan-rule limits.
                .tap_io(|_| {});
            Ok(tokio::spawn(async move {
                if let Err(e) = axum::serve(
                    tls_listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await
                {
                    warn!("vocab_api TLS serve exited: {e}");
                }
            }))
        }
        None => Ok(tokio::spawn(async move {
            if let Err(e) = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            {
                warn!("vocab_api serve exited: {e}");
            }
        })),
    }
}

#[cfg(feature = "synthetic-native")]
pub(crate) fn stage19_router(app_handle: AppHandle) -> Result<(Router, String), String> {
    let app_state = app_handle.state::<crate::state::AppState>();
    let runtime = rust_medical_assistant_lib::synthetic_native::launch::get();
    if runtime.config.case_id != "mobile_put_frontier"
        || app_state.data_dir != runtime.admission.owned_root.join("data")
    {
        return Err("STAGE19_MOBILE_ROUTER_SCOPE".into());
    }
    let tokens = Arc::new(
        TokenStore::open(
            runtime.admission.owned_root.join("mobile-tokens.db"),
            &[37; 32],
        )
        .map_err(|_| "STAGE19_MOBILE_TOKEN_STORE")?,
    );
    let token = tokens
        .issue("synthetic-stage19")
        .map_err(|_| "STAGE19_MOBILE_TOKEN_ISSUE")?
        .token;
    let state = ApiState {
        db: Arc::clone(&app_state.db),
        edit_coordinator: Arc::clone(&app_state.edit_coordinator),
        tokens,
        chips_changed_tx: tokio::sync::broadcast::channel(16).0,
        dict_changed_tx: tokio::sync::broadcast::channel(16).0,
        content_changed_tx: tokio::sync::broadcast::channel(32).0,
        data_dir: app_state.data_dir.clone(),
        app_handle: app_handle.clone(),
        merge_lock: Arc::new(tokio::sync::Mutex::new(())),
        dict_merge_lock: Arc::new(tokio::sync::Mutex::new(())),
        fail_limiter: Arc::new(medical_security::rate_limiter::AuthAdmissionGuard::new(5)),
        jobs: Arc::new(mobile::JobRegistry::new()),
    };
    // No fake routes/generation server: only the exact production router.
    // The caller binds the single admitted loopback port (127.0.0.1), never
    // 0.0.0.0, and serves the bare Router without `into_make_service_with_connect_info`,
    // so attach loopback ConnectInfo for the PHI peer-IP middleware.
    let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    Ok((
        build_router(state).layer(axum::Extension(ConnectInfo(loopback))),
        token,
    ))
}

/// Verified bearer-token client ID inserted into request extensions by
/// [`require_bearer_auth`]. Handlers that need the calling client's ID
/// (e.g. `POST /v1/devices/self`) extract `axum::Extension<AuthenticatedClient>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AuthenticatedClient(pub(super) i64);

/// Run a database closure on the Tokio blocking pool.
///
/// Shared spine for handlers that touch SQLite: clone the pool `Arc`,
/// `spawn_blocking`, check out `db.conn()` (500 on pool failure), run the
/// closure, 500 on join failure. The closure owns its error mapping and also
/// receives the `Arc<Database>` for paths that re-enter the repo layer with
/// it (e.g. `save_recording_field_inner`).
pub(super) async fn with_conn<T, F, R>(state: &ApiState<R>, f: F) -> Result<T, StatusCode>
where
    R: tauri::Runtime,
    T: Send + 'static,
    F: FnOnce(Arc<medical_db::Database>, medical_db::PooledConnection) -> Result<T, StatusCode>
        + Send
        + 'static,
{
    let db = Arc::clone(&state.db);
    tokio::task::spawn_blocking(move || {
        let conn = db.conn().map_err(|_| {
            warn!("vocab_api: db pool checkout failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        f(db, conn)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

/// Assemble the full vocab/templates/dictionary/chips/content router.
/// Split from [`spawn`] so route-level tests can drive the router with an
/// in-memory database and a mock app handle, without binding a port.
/// Maximum JSON request body size for metadata/sync routes (16 MiB, #41).
const JSON_BODY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum binary audio upload size for recording transfer routes (1 GiB).
const AUDIO_BODY_LIMIT_BYTES: usize = 1024 * 1024 * 1024;
/// PHI-safe 403 body returned when a non-Tailscale/non-loopback peer hits a PHI route.
const PHI_TRANSPORT_FORBIDDEN_MSG: &str = "PHI routes require Tailscale or loopback transport";

/// Returns `true` when `ip` is a loopback address (`127.0.0.0/8`, `::1`) or
/// a Tailscale tailnet address (`100.64.0.0/10` CGNAT, `fd7a:115c:a1e0::/48`
/// Tailscale IPv6), unwrapping IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`)
/// before classification.
///
/// Clinic LAN RFC1918 addresses (`10/8`, `172.16/12`, `192.168/16`), generic
/// IPv6 ULA outside `fd7a:115c:a1e0::/48`, link-local addresses, and public
/// IPs all return `false`.
pub(super) fn is_tailscale_or_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_tailscale_or_loopback_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_tailscale_or_loopback_ipv4(v4);
            }
            if v6.is_loopback() {
                return true;
            }
            let [s0, s1, s2, ..] = v6.segments();
            // Tailscale IPv6 ULA prefix: fd7a:115c:a1e0::/48
            s0 == 0xfd7a && s1 == 0x115c && s2 == 0xa1e0
        }
    }
}

fn is_tailscale_or_loopback_ipv4(v4: Ipv4Addr) -> bool {
    if v4.is_loopback() {
        return true;
    }
    let [a, b, _, _] = v4.octets();
    // Tailscale CGNAT: 100.64.0.0/10 (100.64.0.0 ..= 100.127.255.255)
    a == 100 && (64..=127).contains(&b)
}

/// Coarse, PHI-safe classification of a rejected peer IP for diagnostic logs
/// (never logs request paths, tokens, or clinical content).
fn rejected_peer_class(ip: IpAddr) -> &'static str {
    let v4 = match ip {
        IpAddr::V4(v4) => Some(v4),
        IpAddr::V6(v6) => v6.to_ipv4_mapped(),
    };
    if let Some(v4) = v4 {
        let [a, b, _, _] = v4.octets();
        if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) {
            return "lan_rfc1918";
        }
        if v4.is_link_local() {
            return "link_local";
        }
        return "other_ipv4";
    }
    if let IpAddr::V6(v6) = ip {
        let seg0 = v6.segments()[0];
        if seg0 & 0xffc0 == 0xfe80 {
            return "link_local_ipv6";
        }
        if seg0 & 0xfe00 == 0xfc00 {
            return "ula_non_tailscale";
        }
    }
    "other_ipv6"
}

/// Axum middleware enforcing that PHI-bearing routes (`/v1/content/*`,
/// `/v1/recordings/*`, `/v1/jobs/*`) are reachable only from Tailscale or
/// loopback peers. Fails closed with `403 Forbidden` if `ConnectInfo<SocketAddr>`
/// is missing or outside the allowed ranges.
pub(super) async fn require_tailscale_or_loopback_peer(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, (StatusCode, &'static str)> {
    let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>().copied() else {
        warn!(
            status = StatusCode::FORBIDDEN.as_u16(),
            "vocab_api: rejected PHI request (missing peer ConnectInfo)"
        );
        return Err((StatusCode::FORBIDDEN, PHI_TRANSPORT_FORBIDDEN_MSG));
    };
    if !is_tailscale_or_loopback_ip(addr.ip()) {
        warn!(
            status = StatusCode::FORBIDDEN.as_u16(),
            peer_class = rejected_peer_class(addr.ip()),
            "vocab_api: rejected PHI request from non-Tailscale/non-loopback peer"
        );
        return Err((StatusCode::FORBIDDEN, PHI_TRANSPORT_FORBIDDEN_MSG));
    }
    Ok(next.run(req).await)
}

/// Axum middleware that enforces bearer authentication + pre-validation
/// admission control BEFORE request body extraction or JSON deserialization (#41).
///
/// Offloads `authorize()` onto `tokio::task::spawn_blocking` so SQLCipher
/// token validation and debounced `last_seen_at` writes never stall Tokio
/// async worker threads, and stores [`AuthenticatedClient`] in request
/// extensions so downstream handlers never re-run bearer validation.
async fn require_bearer_auth<R: tauri::Runtime>(
    axum::extract::State(state): axum::extract::State<ApiState<R>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, StatusCode> {
    let headers = req.headers().clone();
    let auth_state = state.clone();
    let client_id = tokio::task::spawn_blocking(move || authorize(&auth_state, &headers))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    req.extensions_mut().insert(AuthenticatedClient(client_id));
    Ok(next.run(req).await)
}

pub(super) fn build_router<R: tauri::Runtime>(state: ApiState<R>) -> Router {
    // Non-PHI routes: reachable on LAN or Tailscale (bearer-authenticated).
    let lan_routes = Router::new()
        .route(
            "/v1/vocabulary",
            get(vocabulary::list_handler)
                .post(vocabulary::insert_handler)
                .delete(vocabulary::delete_all_handler),
        )
        .route("/v1/vocabulary/count", get(vocabulary::count_handler))
        .route(
            "/v1/vocabulary/upsert",
            axum::routing::post(vocabulary::upsert_handler),
        )
        .route(
            "/v1/vocabulary/{id}",
            put(vocabulary::update_handler).delete(vocabulary::delete_handler),
        )
        .route(
            "/v1/context-templates",
            get(context_templates::templates_list_handler),
        )
        .route(
            "/v1/context-templates/upsert",
            axum::routing::post(context_templates::templates_upsert_handler),
        )
        .route(
            "/v1/context-templates/rename",
            axum::routing::post(context_templates::templates_rename_handler),
        )
        .route(
            "/v1/context-templates/delete",
            axum::routing::post(context_templates::templates_delete_handler),
        )
        .route(
            "/v1/user-dictionary",
            get(user_dictionary::dict_list_handler).post(user_dictionary::dict_add_handler),
        )
        .route(
            "/v1/user-dictionary/{word}",
            axum::routing::delete(user_dictionary::dict_remove_handler),
        )
        .route(
            "/v1/user-dictionary/sync",
            post(user_dictionary::dict_sync_handler),
        )
        .route(
            "/v1/user-dictionary/sync-full",
            post(user_dictionary::dict_sync_full_handler),
        )
        .route(
            "/v1/user-dictionary/events",
            get(user_dictionary::dict_events_handler),
        )
        .route(
            "/v1/condition-chips",
            get(condition_chips::condition_chips_list_handler),
        )
        .route(
            "/v1/condition-chips/sync",
            post(condition_chips::condition_chips_sync_handler),
        )
        .route(
            "/v1/condition-chips/events",
            get(condition_chips::condition_chips_events_handler),
        )
        .route(
            "/v1/devices/self",
            post(mobile::devices_self_revoke_handler),
        )
        .route_layer(DefaultBodyLimit::max(JSON_BODY_LIMIT_BYTES))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    // PHI routes (/v1/content/*, /v1/recordings/*, /v1/jobs/*): restricted to
    // Tailscale or loopback peers so LAN clients cannot bypass ContentRemote's
    // Tailscale gate. Peer-IP check wraps bearer auth so LAN probes fail
    // immediately with 403 before touching SQLite or the auth fail-limiter.
    let phi_json_routes = Router::new()
        .route(
            "/v1/content/sync",
            get(content_sync::content_sync_pull_handler)
                .post(content_sync::content_sync_push_handler),
        )
        .route(
            "/v1/content/sync/meta",
            get(content_sync::content_sync_meta_handler),
        )
        .route(
            "/v1/content/events",
            get(content_sync::content_events_handler),
        )
        .route("/v1/jobs/{recording_id}", get(mobile::job_status_handler))
        .route(
            "/v1/jobs/{recording_id}/events",
            get(mobile::job_events_handler),
        )
        .route(
            "/v1/recordings/{id}/documents/{doc_type}",
            get(mobile::document_get_handler).put(mobile::document_put_handler),
        )
        .route("/v1/recordings/{id}/export", get(mobile::export_handler))
        .route_layer(DefaultBodyLimit::max(JSON_BODY_LIMIT_BYTES));

    // Audio transfer routes retain the 1 GiB body limit for multi-hour recordings
    // without enlarging JSON route limits (#41).
    let phi_audio_routes = Router::new()
        .route(
            "/v1/content/audio/{recording_id}",
            get(audio::content_audio_get_handler).put(audio::content_audio_put_handler),
        )
        .route(
            "/v1/recordings",
            post(mobile::create_recording_handler).get(mobile::list_recordings_handler),
        )
        .route_layer(DefaultBodyLimit::max(AUDIO_BODY_LIMIT_BYTES));

    let phi_routes = phi_json_routes
        .merge(phi_audio_routes)
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ))
        .route_layer(axum::middleware::from_fn(
            require_tailscale_or_loopback_peer,
        ));

    lan_routes.merge(phi_routes).with_state(state)
}

/// Merge a `/v1/recordings/{id}/generate/{doc_type}` sub-router onto `router`
/// with the exact PHI middleware stack (`DefaultBodyLimit` -> bearer auth ->
/// Tailscale/loopback peer-IP gate). Shared between production `spawn_with_tls`
/// and `TestApp` so route tests exercise the identical middleware chain.
pub(super) fn attach_generate_route<R: tauri::Runtime>(
    router: Router,
    state: ApiState<R>,
    generate_subrouter: Router,
) -> Router {
    router.merge(
        generate_subrouter
            .route_layer(DefaultBodyLimit::max(JSON_BODY_LIMIT_BYTES))
            .route_layer(axum::middleware::from_fn_with_state(
                state,
                require_bearer_auth,
            ))
            .route_layer(axum::middleware::from_fn(
                require_tailscale_or_loopback_peer,
            )),
    )
}

fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    // RFC 7235: the auth-scheme is case-insensitive.
    let (scheme, rest) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| rest.trim().to_string())
}

fn authorize<R: tauri::Runtime>(
    state: &ApiState<R>,
    headers: &HeaderMap,
) -> Result<i64, StatusCode> {
    let token = match extract_bearer(headers) {
        Some(t) => t,
        None => {
            // Headerless hammering consumes the pre-validation failure budget.
            consume_fail_budget(state, None)?;
            return Err(StatusCode::UNAUTHORIZED);
        }
    };
    // Admission control BEFORE uncached SQLite bearer validation (#30): active
    // tokens in the in-memory hash set always proceed to full validation;
    // unknown/revoked guesses are throttled before hitting SQLite.
    if !state.tokens.has_active_token_hash(&token)
        && !state.fail_limiter.admit_before_validate(&token)
    {
        if let Some(total) = state.fail_limiter.note_throttled() {
            warn!(
                throttled_total = total,
                "vocab_api: 429 rate-limited before bearer validation"
            );
        }
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let row = match state.tokens.validate(&token) {
        Ok(Some(row)) => row,
        Ok(None) => {
            consume_fail_budget(state, Some(&token))?;
            return Err(StatusCode::UNAUTHORIZED);
        }
        Err(_) => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    };
    state.fail_limiter.record_valid(&token);
    let _ = state.tokens.touch(row.id);
    Ok(row.id)
}

/// Consume one slot from the failed-auth budget; 429 when drained.
fn consume_fail_budget<R: tauri::Runtime>(
    state: &ApiState<R>,
    token: Option<&str>,
) -> Result<(), StatusCode> {
    if state.fail_limiter.record_failure(token) {
        if let Some(total) = state.fail_limiter.note_throttled() {
            warn!(
                throttled_total = total,
                "vocab_api: 429 rate-limited (failed-auth budget exhausted)"
            );
        }
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    Ok(())
}

#[cfg(test)]
mod tls_tests {
    use super::*;

    #[tokio::test]
    async fn vocab_api_serves_real_https_and_rejects_mismatched_fingerprint() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
        let tokens = Arc::new(
            TokenStore::open(dir.path().join("tokens.db"), &[7u8; 32]).expect("token store"),
        );
        let issued = tokens.issue("tls-vocab-client").expect("issue token");
        let mock_app = tauri::test::mock_app();
        let state = ApiState {
            edit_coordinator: Arc::new(crate::edit_coordinator::EditCoordinator::new(Arc::clone(
                &db,
            ))),
            db,
            tokens,
            chips_changed_tx: tokio::sync::broadcast::channel(16).0,
            dict_changed_tx: tokio::sync::broadcast::channel(16).0,
            content_changed_tx: tokio::sync::broadcast::channel(32).0,
            data_dir: dir.path().to_path_buf(),
            app_handle: mock_app.handle().clone(),
            merge_lock: Arc::new(tokio::sync::Mutex::new(())),
            dict_merge_lock: Arc::new(tokio::sync::Mutex::new(())),
            fail_limiter: Arc::new(medical_security::rate_limiter::AuthAdmissionGuard::new(5)),
            jobs: Arc::new(mobile::JobRegistry::new()),
        };
        let app = build_router(state);

        let server_id =
            medical_sharing::tls::TlsIdentity::generate_ephemeral().expect("server tls");
        let wrong_id = medical_sharing::tls::TlsIdentity::generate_ephemeral().expect("wrong tls");
        let acceptor = medical_sharing::tls::build_tls_acceptor(&server_id).expect("acceptor");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let handle = spawn_router_on_listener(listener, app, Some(acceptor))
            .expect("spawn TLS vocab router");

        let url = format!("https://{addr}/v1/vocabulary/count");

        // Matching pinned client with valid bearer reaches the route over HTTPS.
        let good_client = medical_sharing::tls::build_pinned_reqwest_client(
            server_id.fingerprint(),
            Some(std::time::Duration::from_secs(5)),
        )
        .expect("good client");
        let resp = good_client
            .get(&url)
            .bearer_auth(&issued.token)
            .send()
            .await
            .expect("HTTPS GET /v1/vocabulary/count must succeed");
        assert_eq!(resp.status(), StatusCode::OK);

        // Missing bearer over HTTPS is still rejected with 401.
        let unauth = good_client
            .get(&url)
            .send()
            .await
            .expect("unauthenticated HTTPS request");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Mismatched TLS fingerprint is rejected at handshake time.
        let bad_client = medical_sharing::tls::build_pinned_reqwest_client(
            wrong_id.fingerprint(),
            Some(std::time::Duration::from_secs(5)),
        )
        .expect("bad client");
        assert!(
            bad_client
                .get(&url)
                .bearer_auth(&issued.token)
                .send()
                .await
                .is_err(),
            "mismatched TLS fingerprint must be rejected on vocab API"
        );

        handle.abort();
        let _ = handle.await;
    }

    /// Regression test: PHI routes require `ConnectInfo<SocketAddr>` in
    /// `require_tailscale_or_loopback_peer`. Over `TlsListener`, Axum 0.8
    /// requires `.tap_io(|_| {})` + `into_make_service_with_connect_info::<SocketAddr>()`
    /// so loopback/Tailscale peers are not rejected with 403 Forbidden.
    #[tokio::test]
    async fn vocab_api_phi_routes_receive_connect_info_over_tls_and_plaintext() {
        for use_tls in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let db = Arc::new(Database::open_in_memory().expect("in-memory db"));
            let tokens = Arc::new(
                TokenStore::open(dir.path().join("tokens.db"), &[9u8; 32]).expect("token store"),
            );
            let issued = tokens.issue("tls-phi-client").expect("issue token");
            let mock_app = tauri::test::mock_app();
            let state = ApiState {
                edit_coordinator: Arc::new(crate::edit_coordinator::EditCoordinator::new(
                    Arc::clone(&db),
                )),
                db,
                tokens,
                chips_changed_tx: tokio::sync::broadcast::channel(16).0,
                dict_changed_tx: tokio::sync::broadcast::channel(16).0,
                content_changed_tx: tokio::sync::broadcast::channel(32).0,
                data_dir: dir.path().to_path_buf(),
                app_handle: mock_app.handle().clone(),
                merge_lock: Arc::new(tokio::sync::Mutex::new(())),
                dict_merge_lock: Arc::new(tokio::sync::Mutex::new(())),
                fail_limiter: Arc::new(medical_security::rate_limiter::AuthAdmissionGuard::new(5)),
                jobs: Arc::new(mobile::JobRegistry::new()),
            };
            let app = build_router(state);

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("local_addr");

            let (scheme, client, handle) = if use_tls {
                let server_id =
                    medical_sharing::tls::TlsIdentity::generate_ephemeral().expect("server tls");
                let acceptor =
                    medical_sharing::tls::build_tls_acceptor(&server_id).expect("acceptor");
                let handle = spawn_router_on_listener(listener, app, Some(acceptor))
                    .expect("spawn TLS vocab router");
                let client = medical_sharing::tls::build_pinned_reqwest_client(
                    server_id.fingerprint(),
                    Some(std::time::Duration::from_secs(5)),
                )
                .expect("pinned client");
                ("https", client, handle)
            } else {
                let handle = spawn_router_on_listener(listener, app, None)
                    .expect("spawn plaintext vocab router");
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(5))
                    .build()
                    .expect("plaintext client");
                ("http", client, handle)
            };

            for route in ["/v1/content/sync/meta", "/v1/recordings"] {
                let url = format!("{scheme}://{addr}{route}");
                let resp = client
                    .get(&url)
                    .bearer_auth(&issued.token)
                    .send()
                    .await
                    .unwrap_or_else(|e| panic!("GET {url} failed: {e}"));
                assert_eq!(
                    resp.status(),
                    StatusCode::OK,
                    "loopback PHI route {route} (tls={use_tls}) must pass ConnectInfo peer gate, not 403"
                );
            }

            // Missing bearer on loopback PHI route must fail with 401 (after passing peer gate), not 403.
            let unauth = client
                .get(format!("{scheme}://{addr}/v1/content/sync/meta"))
                .send()
                .await
                .expect("unauthenticated PHI request");
            assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

            handle.abort();
            let _ = handle.await;
        }
    }
}
