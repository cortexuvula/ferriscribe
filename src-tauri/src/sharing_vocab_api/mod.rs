//! Server-canonical sync APIs for paired clients (vocabulary, context
//! templates, and the per-user spellcheck dictionary). Lives on the
//! office server alongside the sharing service. Bearer-validated against
//! the same `TokenStore` the auth proxy uses, so any client whose
//! pairing has been revoked is rejected here too.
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

use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use medical_db::Database;
use medical_sharing::token_store::TokenStore;
use std::path::PathBuf;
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

/// A running vocab API server: the serve task plus the mobile
/// job-registry event forwarders registered for it.
///
/// Aborting `server` alone is NOT enough — `detach` MUST also be called
/// when sharing stops, or the forwarders leak (they hold the `JobRegistry`
/// and fire on every progress event until the app exits; each stop→start
/// cycle adds two more).
pub(crate) struct VocabApiHandle {
    pub(crate) server: tokio::task::JoinHandle<()>,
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
    let jobs = Arc::new(mobile::JobRegistry::new());
    let edit_coordinator = app_handle
        .try_state::<crate::state::AppState>()
        .map(|state| Arc::clone(&state.edit_coordinator))
        .ok_or_else(|| {
            medical_core::error::AppError::Other(
                "mobile API requires the application edit coordinator".into(),
            )
        })?;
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
    let app = build_router(state.clone()).merge(
        mobile::generate_route(state.clone())
            .layer(DefaultBodyLimit::max(JSON_BODY_LIMIT_BYTES))
            .layer(axum::middleware::from_fn_with_state(
                state,
                require_bearer_auth,
            )),
    );

    let addr: std::net::SocketAddr = format!("0.0.0.0:{port}")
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
    let detach: Box<dyn FnOnce() + Send + Sync> =
        Box::new(move || mobile::detach_event_forwarders(&app_handle, forwarders));
    info!(port, tls = tls_enabled, "vocab API listening");
    Ok(VocabApiHandle { server, detach })
}

/// Spawn `axum::serve` over `listener`, optionally terminating TLS when `tls`
/// is `Some`. Isolated to the accept loop so HTTP and HTTPS share the exact
/// same router and middleware stack.
fn spawn_router_on_listener(
    listener: tokio::net::TcpListener,
    app: Router,
    tls: Option<medical_sharing::tls::TlsAcceptor>,
) -> Result<tokio::task::JoinHandle<()>, medical_core::error::AppError> {
    match tls {
        Some(acceptor) => {
            let tls_listener = medical_sharing::tls::TlsListener::new(listener, acceptor)
                .map_err(|e| format!("vocab_api tls listener: {e}"))?;
            Ok(tokio::spawn(async move {
                if let Err(e) = axum::serve(tls_listener, app).await {
                    warn!("vocab_api TLS serve exited: {e}");
                }
            }))
        }
        None => Ok(tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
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
    // The caller binds the single admitted loopback port, never 0.0.0.0.
    Ok((build_router(state), token))
}

/// Assemble the full vocab/templates/dictionary/chips/content router.
/// Split from [`spawn`] so route-level tests can drive the router with an
/// in-memory database and a mock app handle, without binding a port.
/// Maximum JSON request body size for metadata/sync routes (16 MiB, #41).
const JSON_BODY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum binary audio upload size for recording transfer routes (1 GiB).
const AUDIO_BODY_LIMIT_BYTES: usize = 1024 * 1024 * 1024;

/// Axum middleware that enforces bearer authentication + pre-validation
/// admission control BEFORE request body extraction or JSON deserialization (#41).
///
/// Offloads `authorize()` onto `tokio::task::spawn_blocking` so SQLCipher
/// token validation and debounced `last_seen_at` writes never stall Tokio
/// async worker threads.
async fn require_bearer_auth<R: tauri::Runtime>(
    axum::extract::State(state): axum::extract::State<ApiState<R>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Result<axum::response::Response, StatusCode> {
    let headers = req.headers().clone();
    let auth_state = state.clone();
    tokio::task::spawn_blocking(move || authorize(&auth_state, &headers))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(next.run(req).await)
}

pub(super) fn build_router<R: tauri::Runtime>(state: ApiState<R>) -> Router {
    let json_routes = Router::new()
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
        .route(
            "/v1/devices/self",
            post(mobile::devices_self_revoke_handler),
        )
        .layer(DefaultBodyLimit::max(JSON_BODY_LIMIT_BYTES));

    // Audio transfer routes retain the 1 GiB body limit for multi-hour recordings
    // without enlarging JSON route limits (#41).
    let audio_routes = Router::new()
        .route(
            "/v1/content/audio/{recording_id}",
            get(audio::content_audio_get_handler).put(audio::content_audio_put_handler),
        )
        .route(
            "/v1/recordings",
            post(mobile::create_recording_handler).get(mobile::list_recordings_handler),
        )
        .layer(DefaultBodyLimit::max(AUDIO_BODY_LIMIT_BYTES));

    json_routes
        .merge(audio_routes)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ))
        .with_state(state)
}

pub(super) fn extract_bearer(headers: &HeaderMap) -> Option<String> {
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

pub(super) fn authorize<R: tauri::Runtime>(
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
}
