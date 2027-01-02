//! Route-level tests for the sharing vocab API — the HTTP surface paired
//! clients drive against the machine holding the PHI database. These were
//! the app's least-tested code before 2026-08-25 (~1,900 lines, one test):
//! routing, bearer auth, payload validation, and the CRUD/merge handlers
//! are exercised here through the real axum router (`tower::ServiceExt::
//! oneshot`), with an in-memory database, a real `TokenStore` in a temp
//! dir, and tauri's `MockRuntime` app handle.
//!
//! Deliberately NOT covered here: SSE streams (`/events` endpoints need a
//! long-lived connection shape that oneshot can't express). The audio
//! byte round-trip IS covered here (`audio_roundtrip_tests`): encrypted
//! through the global mock keychain provider on the handler's
//! spawn_blocking threads.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use medical_db::Database;
use medical_sharing::token_store::TokenStore;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{ApiState, build_router};

fn loopback_peer() -> SocketAddr {
    "127.0.0.1:50000".parse().expect("loopback socket addr")
}

struct TestApp {
    router: Router,
    token: String,
    tokens: Arc<TokenStore>,
    /// In-memory database (also inside the router's state) for direct
    /// seeding/inspection in tests.
    db: Arc<Database>,
    /// The router's own state, retained for direct handler-core tests
    /// (e.g. the generate-validation module below).
    state: ApiState<tauri::test::MockRuntime>,
    /// Keeps the mock app (event loop owner) and the temp token-store dir
    /// alive for the lifetime of the test.
    _app: tauri::App<tauri::test::MockRuntime>,
    _tmp: tempfile::TempDir,
}

async fn test_app() -> TestApp {
    test_app_with_db(Arc::new(Database::open_in_memory().expect("in-memory db"))).await
}

async fn test_app_with_db(db: Arc<Database>) -> TestApp {
    let db_for_app = Arc::clone(&db);
    let tmp = tempfile::tempdir().expect("tempdir");
    let tokens =
        Arc::new(TokenStore::open(tmp.path().join("tokens.db"), &[7u8; 32]).expect("token store"));
    let issued = tokens.issue("route-tests").expect("issue token");
    let tokens_for_state = Arc::clone(&tokens);
    let app = tauri::test::mock_app();
    let jobs = Arc::new(super::mobile::JobRegistry::new());
    // Same bridge the real spawn() installs — lets tests drive the registry
    // by emitting pipeline/generation events the way the commands do.
    // (Never detached here: the mock app dies with the test.)
    let _ = super::mobile::attach_event_forwarders(app.handle(), &jobs);
    let state = ApiState {
        edit_coordinator: Arc::new(crate::edit_coordinator::EditCoordinator::new(Arc::clone(
            &db,
        ))),
        db,
        tokens: tokens_for_state,
        chips_changed_tx: tokio::sync::broadcast::channel(16).0,
        dict_changed_tx: tokio::sync::broadcast::channel(16).0,
        content_changed_tx: tokio::sync::broadcast::channel(32).0,
        data_dir: tmp.path().to_path_buf(),
        app_handle: app.handle().clone(),
        merge_lock: Arc::new(tokio::sync::Mutex::new(())),
        dict_merge_lock: Arc::new(tokio::sync::Mutex::new(())),
        fail_limiter: Arc::new(medical_security::rate_limiter::AuthAdmissionGuard::new(5)),
        jobs,
    };
    TestApp {
        router: build_router(state.clone()),
        token: issued.token,
        tokens,
        db: db_for_app,
        state,
        _app: app,
        _tmp: tmp,
    }
}

/// One-shot request through the real router as a loopback peer. Returns
/// `(status, parsed body)`.
async fn req(
    app: &TestApp,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    req_with_peer(app, method, uri, bearer, body, Some(loopback_peer())).await
}

/// One-shot request through the real router with an explicit peer
/// `SocketAddr` (or `None` to test missing `ConnectInfo` fail-closed).
async fn req_with_peer(
    app: &TestApp,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
    peer: Option<SocketAddr>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(b) = bearer {
        builder = builder.header("authorization", format!("Bearer {b}"));
    }
    let body = match body {
        Some(v) => Body::from(v.to_string()),
        None => Body::empty(),
    };
    let mut request = builder.body(body).expect("request");
    if let Some(addr) = peer {
        request.extensions_mut().insert(ConnectInfo(addr));
    }
    let response = app
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, json)
}

fn authed(app: &TestApp) -> Option<&str> {
    Some(app.token.as_str())
}

// ── Auth ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn auth_rejects_missing_and_wrong_bearer_on_every_route_group() {
    // Fresh app per route: authorize now consumes a shared fail-limiter
    // bucket on bad/missing bearers (5 slots), and 12 failures in one app
    // would trip 429s instead of the exact 401s asserted here.
    for uri in [
        "/v1/vocabulary",
        "/v1/context-templates",
        "/v1/user-dictionary",
        "/v1/condition-chips",
        "/v1/content/sync/meta",
        "/v1/content/audio/00000000-0000-0000-0000-000000000000",
    ] {
        let app = test_app().await;
        let (status, _) = req(&app, "GET", uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no bearer on {uri}");
        let (status, _) = req(&app, "GET", uri, Some("forged-token"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "bad bearer on {uri}");
    }
}

#[tokio::test]
async fn auth_rate_limits_after_budget_exhausted() {
    let app = test_app().await;
    // 5-slot bucket: the first 5 forged attempts get honest 401s, the 6th
    // onward get 429 until the bucket refills.
    let mut saw_401 = 0;
    let mut saw_429 = false;
    for _ in 0..8 {
        let (status, _) = req(&app, "GET", "/v1/vocabulary", Some("forged-token"), None).await;
        match status {
            StatusCode::UNAUTHORIZED => saw_401 += 1,
            StatusCode::TOO_MANY_REQUESTS => saw_429 = true,
            other => panic!("expected 401 or 429, got {other} on /v1/vocabulary"),
        }
    }
    assert_eq!(saw_401, 5, "exactly the bucket size gets honest 401s");
    assert!(saw_429, "budget exhaustion must throttle");
}

#[tokio::test]
async fn auth_rejects_revoked_token() {
    let app = test_app().await;
    let (status, _) = req(&app, "GET", "/v1/vocabulary", authed(&app), None).await;
    assert_eq!(status, StatusCode::OK);

    // Revoke every client row; the previously valid token must now 401 —
    // pairing revocation is the PHI boundary for this whole API.
    for row in app.tokens.list().expect("list clients") {
        app.tokens.revoke(row.id).expect("revoke");
    }
    let (status, _) = req(&app, "GET", "/v1/vocabulary", authed(&app), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

// ── Vocabulary ──────────────────────────────────────────────────────────────

#[tokio::test]
async fn vocabulary_crud_roundtrip() {
    let app = test_app().await;

    // Insert.
    let (status, entry) = req(
        &app,
        "POST",
        "/v1/vocabulary",
        authed(&app),
        Some(json!({"find_text": "hte", "replacement": "the"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "insert: {entry}");
    let id = entry["id"].as_str().expect("id").to_string();

    // List contains it; count is (total, enabled).
    let (status, list) = req(&app, "GET", "/v1/vocabulary", authed(&app), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().expect("list").len(), 1);
    let (status, count) = req(&app, "GET", "/v1/vocabulary/count", authed(&app), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(count, json!([1, 1]), "count = {count}");

    // Update by id.
    let (status, updated) = req(
        &app,
        "PUT",
        &format!("/v1/vocabulary/{id}"),
        authed(&app),
        Some(json!({"find_text": "hte", "replacement": "THE", "enabled": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update: {updated}");
    assert_eq!(updated["replacement"], "THE");
    assert_eq!(updated["enabled"], false);

    // Malformed uuid → 400, not 500.
    let (status, _) = req(
        &app,
        "PUT",
        "/v1/vocabulary/not-a-uuid",
        authed(&app),
        Some(json!({"find_text": "x", "replacement": "y"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Delete one → 204, list empty again.
    let (status, _) = req(
        &app,
        "DELETE",
        &format!("/v1/vocabulary/{id}"),
        authed(&app),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, count) = req(&app, "GET", "/v1/vocabulary/count", authed(&app), None).await;
    assert_eq!(count, json!([0, 0]));
}

// ── Context templates ───────────────────────────────────────────────────────

#[tokio::test]
async fn templates_upsert_rename_delete() {
    let app = test_app().await;

    let (status, tpl) = req(
        &app,
        "POST",
        "/v1/context-templates/upsert",
        authed(&app),
        Some(json!({"name": "Cardio follow-up", "body": "Cardiac history: ..."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "upsert: {tpl}");
    assert_eq!(tpl["name"], "Cardio follow-up");

    let (_, list) = req(&app, "GET", "/v1/context-templates", authed(&app), None).await;
    assert_eq!(list.as_array().expect("list").len(), 1);

    let (status, renamed) = req(
        &app,
        "POST",
        "/v1/context-templates/rename",
        authed(&app),
        Some(json!({"old_name": "Cardio follow-up", "new_name": "Cardio FU"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rename: {renamed}");
    assert_eq!(renamed["name"], "Cardio FU");

    let (status, _) = req(
        &app,
        "POST",
        "/v1/context-templates/delete",
        authed(&app),
        Some(json!({"name": "Cardio FU"})),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Deleting a missing template returns 404 Not Found, never silently 204s
    // or 500s.
    let (status, _) = req(
        &app,
        "POST",
        "/v1/context-templates/delete",
        authed(&app),
        Some(json!({"name": "missing"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ── User dictionary ─────────────────────────────────────────────────────────

/// The feedback-storm fix (tracked item 7): every client list pushes a full
/// sync, so the server must broadcast `dict_changed` ONLY when a merge
/// actually wrote something — otherwise each broadcast makes other clients
/// re-list, which pushes again, amplifying forever.
#[tokio::test]
async fn dictionary_sync_suppresses_broadcast_on_noop_merges() {
    let app = test_app().await;
    // Subscribe to the SSE-side broadcast channel before syncing.
    let mut events = app.state.dict_changed_tx.subscribe();

    // An empty push merges nothing — no broadcast.
    let (status, body) = req(
        &app,
        "POST",
        "/v1/user-dictionary/sync",
        authed(&app),
        Some(json!([])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "empty sync: {body}");
    assert!(
        matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "a no-op merge must not broadcast"
    );

    // A push carrying a new word DOES broadcast.
    let (status, body) = req(
        &app,
        "POST",
        "/v1/user-dictionary/sync",
        authed(&app),
        Some(json!([{
            "id": "11111111-1111-1111-1111-111111111111",
            "word": "metformin",
            "updated_at": "2026-09-07T00:00:00.000Z",
            "deleted_at": null
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "word sync: {body}");
    assert!(events.try_recv().is_ok(), "a real change must broadcast");

    // Re-pushing the same (now stale) word is a no-op again.
    let (status, _) = req(
        &app,
        "POST",
        "/v1/user-dictionary/sync",
        authed(&app),
        Some(json!([{
            "id": "11111111-1111-1111-1111-111111111111",
            "word": "metformin",
            "updated_at": "2026-09-07T00:00:00.000Z",
            "deleted_at": null
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "a stale re-push must not broadcast"
    );
}

#[tokio::test]
async fn dictionary_add_list_remove_roundtrip() {
    let app = test_app().await;

    let (status, added) = req(
        &app,
        "POST",
        "/v1/user-dictionary",
        authed(&app),
        Some(json!({"word": "metformin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added, json!(true));

    // Duplicate add is a no-op, not an error.
    let (status, added_again) = req(
        &app,
        "POST",
        "/v1/user-dictionary",
        authed(&app),
        Some(json!({"word": "metformin"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added_again, json!(false));

    let (_, words) = req(&app, "GET", "/v1/user-dictionary", authed(&app), None).await;
    assert_eq!(words, json!(["metformin"]));

    let (status, removed) = req(
        &app,
        "DELETE",
        "/v1/user-dictionary/metformin",
        authed(&app),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed, json!(true));

    let (status, removed_again) = req(
        &app,
        "DELETE",
        "/v1/user-dictionary/metformin",
        authed(&app),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed_again, json!(false));

    let (_, words) = req(&app, "GET", "/v1/user-dictionary", authed(&app), None).await;
    assert_eq!(words, json!([]));
}

#[tokio::test]
async fn dictionary_sync_full_ignores_expired_tombstones_and_suppresses_broadcast() {
    let app = test_app().await;
    let mut events = app.state.dict_changed_tx.subscribe();

    let expired_ts = (chrono::Utc::now() - chrono::Duration::days(400))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();

    let (status, body) = req(
        &app,
        "POST",
        "/v1/user-dictionary/sync-full",
        authed(&app),
        Some(json!([{
            "id": "22222222-2222-2222-2222-222222222222",
            "word": "expiredword",
            "updated_at": expired_ts,
            "deleted_at": expired_ts,
        }])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync-full expired: {body}");
    assert_eq!(body, json!([]));
    assert!(
        matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "expired incoming tombstone must not trigger SSE broadcast"
    );
}

#[tokio::test]
async fn dictionary_add_remove_noop_suppresses_broadcast() {
    let app = test_app().await;
    let mut events = app.state.dict_changed_tx.subscribe();

    // First add broadcasts.
    let (status, added) = req(
        &app,
        "POST",
        "/v1/user-dictionary",
        authed(&app),
        Some(json!({"word": "lisinopril"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added, json!(true));
    assert!(events.try_recv().is_ok());

    // Duplicate add must NOT broadcast.
    let (status, added_again) = req(
        &app,
        "POST",
        "/v1/user-dictionary",
        authed(&app),
        Some(json!({"word": "lisinopril"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added_again, json!(false));
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));

    // Removing a missing word must NOT broadcast.
    let (status, removed_missing) = req(
        &app,
        "DELETE",
        "/v1/user-dictionary/neverexisted",
        authed(&app),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed_missing, json!(false));
    assert!(matches!(
        events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
}

// ── Condition chips ─────────────────────────────────────────────────────────

#[tokio::test]
async fn condition_chips_sync_merges_and_returns_full_list() {
    let app = test_app().await;

    // Client pushes one active chip; server merges and returns the full
    // list (active + tombstones) per the sync contract.
    let chip = json!({
        "id": "hypertension",
        "text": "Hypertension",
        "updated_at": "2026-08-25T00:00:00Z",
        "deleted_at": null,
        "sort_order": 0,
        "use_count": 0,
    });
    let (status, merged) = req(
        &app,
        "POST",
        "/v1/condition-chips/sync",
        authed(&app),
        Some(json!([chip])),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync: {merged}");
    let arr = merged.as_array().expect("merged list");
    assert!(arr.iter().any(|c| c["id"] == "hypertension"));

    // The list endpoint returns the same full view.
    let (status, list) = req(&app, "GET", "/v1/condition-chips", authed(&app), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().expect("list").len(), arr.len());

    // A tombstone pushed by another client must propagate: same id with a
    // newer timestamp and deleted_at set. The GET contract is the FULL list
    // (active + tombstones) — clients derive the active view locally via
    // merge_incoming, so deletions travel through this endpoint too.
    let tombstone = json!({
        "id": "hypertension",
        "text": "Hypertension",
        "updated_at": "2026-08-26T00:00:00Z",
        "deleted_at": "2026-08-26T00:00:00Z",
        "sort_order": 0,
        "use_count": 0,
    });
    let (status, _) = req(
        &app,
        "POST",
        "/v1/condition-chips/sync",
        authed(&app),
        Some(json!([tombstone])),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, list) = req(&app, "GET", "/v1/condition-chips", authed(&app), None).await;
    let stored = list
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "hypertension")
        .expect("tombstone must survive in the full list");
    assert!(
        stored["deleted_at"].is_string(),
        "tombstoned chip must carry deleted_at: {stored}"
    );
}

// ── Content sync pull ────────────────────────────────────────────────────────

/// A purge-ledger read failure must FAIL the pull (2026-10-08 review): the
/// client holds its pull cursor on failure and re-requests the window next
/// cycle, while a 200 with an empty purge list would let the cursor advance
/// past notifications that were never delivered — machines that missed a
/// practice-wide deletion would keep serving a live copy of purged PHI
/// forever. The ledger read is forced to fail by dropping its table.
#[tokio::test]
async fn content_pull_fails_when_the_purge_ledger_is_unreadable() {
    let app = test_app().await;
    {
        let conn = app.db.conn().expect("conn");
        conn.execute("DROP TABLE purged_recordings", [])
            .expect("drop ledger table");
    }

    let (status, body) = req(&app, "GET", "/v1/content/sync?limit=10", authed(&app), None).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a purge-ledger read failure must yield an error response, not an empty purge list (body: {body})"
    );
}

// ── Mobile API ───────────────────────────────────────────────────────────────

mod mobile_api_tests {
    use super::*;
    use tauri::Emitter as _;

    /// Insert a recording row directly for document/export tests.
    fn seed_recording(app: &TestApp, transcript: Option<&str>) -> String {
        let conn = app.db.conn().expect("conn");
        let mut rec = medical_core::types::recording::Recording::new(
            "consult.wav",
            std::path::PathBuf::from("/tmp/consult.wav"),
        );
        rec.transcript = transcript.map(|s| s.to_string());
        medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("seed insert");
        rec.id.to_string()
    }

    /// One-shot raw-bytes request (export responses are not JSON).
    async fn req_bytes(app: &TestApp, uri: &str, bearer: Option<&str>) -> (StatusCode, Vec<u8>) {
        let mut builder = Request::builder().method("GET").uri(uri).header(
            "authorization",
            format!("Bearer {}", bearer.expect("bearer")),
        );
        builder = builder.header("content-type", "application/json");
        let mut request = builder.body(Body::empty()).expect("request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let response = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8 * 1024 * 1024)
            .await
            .expect("body");
        (status, bytes.to_vec())
    }

    #[tokio::test]
    async fn create_recording_roundtrip() {
        let app = test_app().await;
        let (status, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({"filename": "consult-2026-09-06.wav", "duration_seconds": 91.5})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create: {body}");
        let id = body["id"].as_str().expect("id").to_string();
        assert!(uuid::Uuid::parse_str(&id).is_ok(), "server-minted uuid");

        // Stage02 B1a (MobileReceive): creation must leave exactly one
        // durable pending `mobile_receive` reservation for this row — the
        // enumerable "audio still owed" marker.
        {
            use medical_db::audio_artifacts::EvidenceCategory;
            let conn = app.db.conn().expect("conn");
            let rec = uuid::Uuid::parse_str(&id).expect("id uuid");
            let pending: Vec<_> =
                medical_db::audio_artifacts::AudioArtifactsRepo::pending_reservations(&conn)
                    .expect("pending reservations")
                    .into_iter()
                    .filter(|r| r.recording_id == rec)
                    .collect();
            assert_eq!(pending.len(), 1, "one mobile_receive marker per create");
            assert_eq!(
                pending[0].evidence_category,
                EvidenceCategory::MobileReceive
            );
        }

        // Duplicate id → 409.
        let (status, _) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({"id": id, "filename": "again.wav"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Validation: empty filename → 400.
        let (status, _) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({"filename": "   "})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn job_status_requires_known_job() {
        let app = test_app().await;
        let rid = uuid::Uuid::new_v4().to_string();
        let (status, _) = req(&app, "GET", &format!("/v1/jobs/{rid}"), authed(&app), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pipeline_events_drive_job_registry() {
        let app = test_app().await;
        let rid = uuid::Uuid::new_v4().to_string();

        // The commands emit these exact payload shapes — mirror them.
        app._app
            .emit(
                "pipeline-progress",
                serde_json::json!({"recording_id": rid, "stage": "transcribing", "error": null}),
            )
            .unwrap();
        // Events dispatch synchronously on the mock runtime's listeners?
        // Give the (same-thread) dispatch a tick to land.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        let (status, body) = req(&app, "GET", &format!("/v1/jobs/{rid}"), authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "status: {body}");
        assert_eq!(body["stage"], "transcribing");

        // Terminal state, then SSE payload must NOT carry error text.
        app._app
            .emit(
                "pipeline-progress",
                serde_json::json!({"recording_id": rid, "stage": "failed", "error": "PHI-ADJACENT diagnostic"}),
            )
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let (status, body) = req(&app, "GET", &format!("/v1/jobs/{rid}"), authed(&app), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["stage"], "failed");
        // Authenticated GET carries only a fixed safe label, never event text.
        assert_eq!(body["error"], "Processing failed on the host device.");
    }

    #[tokio::test]
    async fn generation_event_maps_started_to_generating_doc() {
        let app = test_app().await;
        let rid = uuid::Uuid::new_v4().to_string();
        app._app
            .emit(
                "generation-progress",
                serde_json::json!({
                    "type": "synopsis",
                    "status": "started",
                    "recording_id": rid,
                    "progress": null
                }),
            )
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let (status, body) = req(&app, "GET", &format!("/v1/jobs/{rid}"), authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "status: {body}");
        assert_eq!(body["stage"], "generating_synopsis");
    }

    /// The registry consumes the EMITTERS' own structs (shared since the
    /// scaffold-dedup branch) — this pins that serializing what the
    /// pipeline/generation commands actually emit still deserializes and
    /// drives the registry. The hand-written-JSON tests above pin the raw
    /// wire shape for frontend compat; this one pins Rust-side compat, so
    /// an emitter field rename fails HERE instead of silently breaking
    /// mobile job staging in production.
    #[tokio::test]
    async fn emitter_struct_serializations_drive_the_registry() {
        let app = test_app().await;
        let rid = uuid::Uuid::new_v4().to_string();

        // Emit the structs themselves — exactly what the emitters do
        // (Tauri serializes the payload; payload() on the listener side is
        // the object JSON).
        app._app
            .emit(
                "pipeline-progress",
                &crate::commands::pipeline::PipelineProgress {
                    recording_id: rid.clone(),
                    stage: crate::job_stages::GENERATING_SOAP.to_string(),
                    error: None,
                },
            )
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let (status, body) = req(&app, "GET", &format!("/v1/jobs/{rid}"), authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "status: {body}");
        assert_eq!(body["stage"], "generating_soap");

        // progress: None is OMITTED from the JSON (skip_serializing_if) —
        // the mobile consumer must tolerate its absence (serde default).
        let generation_payload =
            serde_json::to_string(&crate::commands::generation::GenerationProgress {
                doc_type: "peer_discussion".into(),
                status: crate::job_stages::COMPLETED.into(),
                recording_id: rid.clone(),
                progress: None,
            })
            .expect("serialize generation progress");
        assert!(
            !generation_payload.contains("progress"),
            "None stats must be omitted: {generation_payload}"
        );
        app._app
            .emit(
                "generation-progress",
                &crate::commands::generation::GenerationProgress {
                    doc_type: "peer_discussion".into(),
                    status: crate::job_stages::COMPLETED.into(),
                    recording_id: rid.clone(),
                    progress: None,
                },
            )
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let (status, body) = req(&app, "GET", &format!("/v1/jobs/{rid}"), authed(&app), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["stage"], "completed");
    }

    /// The PUT cap is per-doc-type and 500_000 across the board. Synopsis
    /// specifically: it persists via the metadata patch path, so it must
    /// NOT be routed through the desktop column-cap fallback (50_000) — a
    /// 2026-09-07 regression did exactly that and would have rejected any
    /// legitimately long synopsis re-save from a mobile device.
    #[tokio::test]
    async fn document_put_caps_per_doc_type() {
        let app = test_app().await;
        let rid = seed_recording(&app, Some("Patient reports headache."));

        // 60_000-char synopsis — over the 50_000 fallback, under the cap.
        let long_synopsis = "x".repeat(60_000);
        let (status, body) = req(
            &app,
            "PUT",
            &format!("/v1/recordings/{rid}/documents/synopsis"),
            authed(&app),
            Some(json!({ "content": long_synopsis })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "synopsis 60k: {body}");

        // 500_001-char soap — one over the cap, 413.
        let over = "y".repeat(500_001);
        let (status, body) = req(
            &app,
            "PUT",
            &format!("/v1/recordings/{rid}/documents/soap"),
            authed(&app),
            Some(json!({ "content": over.clone() })),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "soap 500001: {body}");

        // 500_001-char synopsis — also capped at the blanket document cap.
        let (status, body) = req(
            &app,
            "PUT",
            &format!("/v1/recordings/{rid}/documents/synopsis"),
            authed(&app),
            Some(json!({ "content": over })),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "synopsis 500001: {body}"
        );
    }

    #[tokio::test]
    async fn e19_mobile_put_contends_on_actual_shared_target_admission() {
        use medical_db::content_identity::{ContentField, ContentIdentityRepo};
        use std::time::Duration;
        let app = test_app().await;
        let rid = seed_recording(&app, Some("SYNTHETIC_E19_SOURCE"));
        let uuid = uuid::Uuid::parse_str(&rid).unwrap();
        for (doc, field) in [
            ("soap", ContentField::SoapNote),
            ("synopsis", ContentField::Synopsis),
        ] {
            let before = ContentIdentityRepo::snapshot(&app.db.conn().unwrap(), &uuid).unwrap();
            let admission = app
                .state
                .edit_coordinator
                .acquire_producer_admission(uuid, before.incarnation, field)
                .await;
            let uri = format!("/v1/recordings/{rid}/documents/{doc}");
            let blocked = tokio::time::timeout(
                Duration::from_millis(250),
                req(
                    &app,
                    "PUT",
                    &uri,
                    authed(&app),
                    Some(json!({"content":"SYNTHETIC_E19_MOBILE"})),
                ),
            )
            .await;
            assert!(
                blocked.is_err(),
                "E19_MOBILE_MUST_CONTEND_BEFORE_SQL_MUTATION"
            );
            assert_eq!(
                ContentIdentityRepo::snapshot(&app.db.conn().unwrap(), &uuid).unwrap(),
                before,
                "E19_BLOCKED_MOBILE_CANNOT_ADVANCE_IDENTITY"
            );
            drop(admission);
            let (status, _) = tokio::time::timeout(
                Duration::from_secs(3),
                req(
                    &app,
                    "PUT",
                    &uri,
                    authed(&app),
                    Some(json!({"content":"SYNTHETIC_E19_MOBILE"})),
                ),
            )
            .await
            .expect("released request must complete");
            assert_eq!(status, StatusCode::NO_CONTENT);
            let after = ContentIdentityRepo::snapshot(&app.db.conn().unwrap(), &uuid).unwrap();
            let old = before.fields.iter().find(|f| f.field == field).unwrap();
            let new = after.fields.iter().find(|f| f.field == field).unwrap();
            assert_eq!(
                new.generation,
                old.generation + 1,
                "E19_MOBILE_SINGLE_DURABLE_MUTATION_AFTER_RELEASE"
            );
        }
    }

    // Real TCP + encrypted persistence/core evidence. MockRuntime supplies
    // event delivery only: this is NOT a WRY/dirty-frontend/native verdict.
    #[tokio::test]
    async fn e19_real_http_put_serializes_and_preserves_receipt_pending_edit_and_generated_draft() {
        use crate::commands::generation::e2_publish::{
            ProducerPublishOutcome, capture_start_snapshot, publish_or_create_draft,
        };
        use crate::edit_coordinator::{
            OperationStatus, RegisterRequest, SaveOutcome, TrustedContext,
        };
        use medical_db::content_identity::{ContentField, ContentIdentityRepo};
        use std::time::Duration;
        struct Server(tokio::task::JoinHandle<()>);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let files = tempfile::tempdir().unwrap();
        let db_path = files.path().join("synthetic-encrypted.db");
        let db = Arc::new(Database::open(&db_path, Some([39; 32])).unwrap());
        let app = test_app_with_db(Arc::clone(&db)).await;
        let rid = seed_recording(&app, Some("SYNTHETIC_E19_HTTP_SOURCE"));
        let uuid = uuid::Uuid::parse_str(&rid).unwrap();
        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let coordinator = &app.state.edit_coordinator;
        let session = coordinator.begin_session(&ctx).await.unwrap().session_id;
        let identity = ContentIdentityRepo::snapshot(&db.conn().unwrap(), &uuid).unwrap();
        let request = |sequence: &str, generation: &str, value: &str| RegisterRequest {
            operation_id: uuid::Uuid::new_v4(),
            app_epoch: coordinator.app_epoch(),
            session_id: session,
            recording_id: uuid,
            incarnation: identity.incarnation,
            field: ContentField::SoapNote,
            sequence: sequence.into(),
            expected_generation: generation.into(),
            value: value.into(),
        };
        let (a, _) = coordinator
            .register_operation(&ctx, request("1", "0", "SYNTHETIC_DESKTOP_A"))
            .await
            .unwrap();
        let receipt_a = match coordinator
            .save_operation(&ctx, &a.operation_id)
            .await
            .unwrap()
        {
            SaveOutcome::Applied(receipt) => receipt,
            _ => panic!("E19_DESKTOP_A_MUST_APPLY"),
        };
        let (b, _) = coordinator
            .register_operation(&ctx, request("2", "1", "SYNTHETIC_PENDING_B"))
            .await
            .unwrap();
        let start = capture_start_snapshot(
            &db,
            &uuid,
            ContentField::SoapNote,
            &[ContentField::Transcript],
            "synthetic",
            "fixed",
            "soap",
        )
        .unwrap();
        assert!(
            !coordinator
                .producer_frontier_recheck(
                    uuid,
                    identity.incarnation,
                    ContentField::SoapNote,
                    &[ContentField::Transcript]
                )
                .await
        );
        let admission = coordinator
            .acquire_producer_admission(uuid, identity.incarnation, ContentField::SoapNote)
            .await;
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let router = app.router.clone();
        let _server = Server(tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        }));
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut put = Box::pin(
            client
                .put(format!(
                    "http://{address}/v1/recordings/{rid}/documents/soap"
                ))
                .bearer_auth(&app.token)
                .json(&json!({"content":"SYNTHETIC_HTTP_MOBILE"}))
                .send(),
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(250), &mut put)
                .await
                .is_err(),
            "E19_REAL_HTTP_MUST_WAIT_FOR_ACTUAL_FIELD_ADMISSION"
        );
        assert_eq!(
            ContentIdentityRepo::snapshot(&db.conn().unwrap(), &uuid)
                .unwrap()
                .fields
                .iter()
                .find(|f| f.field == ContentField::SoapNote)
                .unwrap()
                .generation,
            1
        );
        drop(admission);
        assert_eq!(put.await.unwrap().status(), reqwest::StatusCode::NO_CONTENT);
        let frontier_clean = coordinator
            .producer_frontier_recheck(
                uuid,
                identity.incarnation,
                ContentField::SoapNote,
                &[ContentField::Transcript],
            )
            .await;
        let draft = publish_or_create_draft(
            &db,
            &start,
            "SYNTHETIC_COMPLETE_GENERATED_BODY",
            "{}",
            vec![],
            vec![],
            frontier_clean,
            "2030-01-01T00:00:00Z",
        );
        assert!(
            matches!(draft, ProducerPublishOutcome::DraftRetained { .. }),
            "E19_HTTP_EDIT_MUST_RETAIN_COMPLETE_GENERATED_DRAFT"
        );
        assert!(
            matches!(
                coordinator
                    .save_operation(&ctx, &b.operation_id)
                    .await
                    .unwrap(),
                SaveOutcome::Conflict {
                    current_generation: 2
                }
            ),
            "E19_PENDING_DESKTOP_B_MUST_NOT_OVERWRITE_MOBILE"
        );
        let replay = match coordinator
            .save_operation(&ctx, &a.operation_id)
            .await
            .unwrap()
        {
            SaveOutcome::Replayed(receipt) => receipt,
            _ => panic!("E19_A_REPLAY_MUST_RETURN_ORIGINAL_RECEIPT"),
        };
        assert_eq!(replay.result_generation, receipt_a.result_generation);
        assert_eq!(replay.value_digest, receipt_a.value_digest);
        coordinator.acknowledge_operation(&ctx, &a).await.unwrap();
        assert!(
            matches!(
                coordinator
                    .operation_status(&ctx, &session, &b.operation_id)
                    .await
                    .unwrap(),
                OperationStatus::Conflict {
                    current_generation: 2
                }
            ),
            "E19_ACK_A_CANNOT_ERASE_PENDING_B"
        );
        let conn = db.conn().unwrap();
        let durable: (String,i64) = conn.query_row("SELECT soap_note,(SELECT generation FROM recording_field_mutations WHERE recording_id=recordings.id AND field='soap_note') FROM recordings WHERE id=?1", [rid.clone()], |r| Ok((r.get(0)?,r.get(1)?))).unwrap();
        assert_eq!(durable, ("SYNTHETIC_HTTP_MOBILE".into(), 2));
        let body: String = conn
            .query_row(
                "SELECT body FROM recording_generated_drafts WHERE recording_id=?1",
                [&rid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(body, "SYNTHETIC_COMPLETE_GENERATED_BODY");
        let receipts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recording_edit_receipts WHERE recording_id=?1",
                [&rid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(receipts, 1, "E19_REPLAY_MUST_NOT_DUPLICATE_DURABLE_RECEIPT");
        let cipher: String = conn
            .query_row("PRAGMA cipher_version", [], |r| r.get(0))
            .unwrap();
        assert!(!cipher.is_empty());
        drop(conn);
        assert_ne!(
            &std::fs::read(db_path).unwrap()[..16],
            b"SQLite format 3\0",
            "E19_HTTP_STORE_MUST_REMAIN_ENCRYPTED"
        );
    }

    #[tokio::test]
    async fn document_get_put_roundtrip_and_revision() {
        let app = test_app().await;
        let rid = seed_recording(&app, Some("Patient reports headache."));
        let uri = format!("/v1/recordings/{rid}/documents/soap_note_field_alias");
        let _ = uri; // placeholder to keep assertions explicit below
        let uri = format!("/v1/recordings/{rid}/documents/soap");
        let (status, body) = req(&app, "GET", &uri, authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "get: {body}");
        assert_eq!(body["doc_type"], "soap");
        assert_eq!(
            body["content"],
            serde_json::Value::Null,
            "not generated yet"
        );

        let (status, _) = req(
            &app,
            "PUT",
            &uri,
            authed(&app),
            Some(json!({"content": "S: edited on phone"})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // Read back + per-field sync revision present.
        let (status, body) = req(&app, "GET", &uri, authed(&app), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["content"], "S: edited on phone");
        assert!(
            body["updated_at"].is_string(),
            "field revision or row stamp must be set: {body}"
        );

        // Invalid doc type → 400; unknown recording → 404.
        let (status, _) = req(
            &app,
            "GET",
            &format!("/v1/recordings/{rid}/documents/nonsense"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let ghost = uuid::Uuid::new_v4().to_string();
        let (status, _) = req(
            &app,
            "GET",
            &format!("/v1/recordings/{ghost}/documents/soap"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn synopsis_document_roundtrip_via_metadata() {
        let app = test_app().await;
        let rid = seed_recording(&app, Some("Patient reports headache."));

        let uri = format!("/v1/recordings/{rid}/documents/synopsis");
        let (status, _) = req(
            &app,
            "PUT",
            &uri,
            authed(&app),
            Some(json!({"content": "Brief: tension headache, follow up 2 weeks."})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        let (status, body) = req(&app, "GET", &uri, authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "get: {body}");
        assert_eq!(
            body["content"],
            "Brief: tension headache, follow up 2 weeks."
        );
    }

    #[tokio::test]
    async fn export_returns_pdf_and_docx_bytes() {
        let app = test_app().await;
        let rid = seed_recording(&app, Some("Patient reports headache."));
        // Seed a SOAP note for export.
        {
            let uuid = uuid::Uuid::parse_str(&rid).unwrap();
            let conn = app.db.conn().expect("conn");
            let mut rec =
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
            rec.soap_note = Some("S: Headache\nA: Tension\nP: Follow up".to_string());
            medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
        }

        let pdf = req_bytes(
            &app,
            &format!("/v1/recordings/{rid}/export?format=pdf&doc_type=soap"),
            authed(&app),
        )
        .await;
        assert_eq!(pdf.0, StatusCode::OK);
        assert!(pdf.1.starts_with(b"%PDF-"), "PDF magic");
        assert!(pdf.1.len() > 500, "non-trivial PDF");

        let docx = req_bytes(
            &app,
            &format!("/v1/recordings/{rid}/export?format=docx&doc_type=soap"),
            authed(&app),
        )
        .await;
        assert_eq!(docx.0, StatusCode::OK);
        assert!(docx.1.starts_with(&[0x50, 0x4B]), "DOCX/ZIP magic");

        // Synopsis export via metadata.
        {
            let uuid = uuid::Uuid::parse_str(&rid).unwrap();
            let conn = app.db.conn().expect("conn");
            let mut rec =
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
            rec.metadata = serde_json::json!({"synopsis": "Brief synopsis text."});
            medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
        }
        let syn = req_bytes(
            &app,
            &format!("/v1/recordings/{rid}/export?format=pdf&doc_type=synopsis"),
            authed(&app),
        )
        .await;
        assert_eq!(syn.0, StatusCode::OK, "synopsis export: status");
        assert!(syn.1.starts_with(b"%PDF-"));

        // Missing content → 404, missing recording → 404, bad format → 400.
        let peer = req_bytes(
            &app,
            &format!("/v1/recordings/{rid}/export?format=pdf&doc_type=peer_discussion"),
            authed(&app),
        )
        .await;
        assert_eq!(peer.0, StatusCode::NOT_FOUND);
        let ghost = uuid::Uuid::new_v4().to_string();
        let (status, _) = req(
            &app,
            "GET",
            &format!("/v1/recordings/{ghost}/export?format=pdf&doc_type=soap"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = req(
            &app,
            "GET",
            &format!("/v1/recordings/{rid}/export?format=rtf&doc_type=soap"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn tombstoned_recordings_are_invisible_to_documents_and_export() {
        // Soft-delete leaks PHI if get_by_id (no deleted_at projection) is
        // used unchecked: documents readable, exports render, PUT silently
        // resurrects the tombstoned row. All three must 404 instead.
        let app = test_app().await;
        let rid = seed_recording(&app, Some("Patient reports headache."));
        let uuid = uuid::Uuid::parse_str(&rid).unwrap();

        // Seed a SOAP note, then tombstone the row.
        {
            let conn = app.db.conn().expect("conn");
            let mut rec =
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid).expect("recording");
            rec.soap_note = Some("S: Headache".to_string());
            medical_db::recordings::RecordingsRepo::update(&conn, &rec).expect("update");
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &uuid).expect("tombstone");
        }

        // GET document → 404 (not the seeded SOAP content).
        let (status, body) = req(
            &app,
            "GET",
            &format!("/v1/recordings/{rid}/documents/soap"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "get: {body}");

        // PUT document → 404; the tombstoned row must gain nothing.
        let (status, _) = req(
            &app,
            "PUT",
            &format!("/v1/recordings/{rid}/documents/soap"),
            authed(&app),
            Some(json!({"content": "resurrection attempt"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        {
            let conn = app.db.conn().expect("conn");
            let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &uuid)
                .expect("row still exists (tombstoned)");
            assert_ne!(rec.soap_note, Some("resurrection attempt".to_string()));
        }

        // Export → 404 (content exists on the tombstoned row but must not
        // render for a paired device).
        let (status, _) = req(
            &app,
            "GET",
            &format!("/v1/recordings/{rid}/export?format=pdf&doc_type=soap"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn recordings_list_pages_by_created_at_with_tiebreak_and_excludes_tombstones() {
        let app = test_app().await;
        let conn = app.db.conn().expect("conn");

        // Five recordings with distinct created_at (newest first: e, d, c, b, a)
        // plus a TIE PAIR (f, g) sharing one timestamp — the cursor boundary
        // must advance past BOTH by (created_at, id), never by timestamp alone.
        let mk = |id: &str, created: &str| {
            let uuid = uuid::Uuid::parse_str(id).expect("uuid");
            let mut rec = medical_core::types::recording::Recording::new(
                format!("{id}.wav"),
                std::path::PathBuf::new(),
            );
            rec.id = uuid;
            rec.created_at = chrono::DateTime::parse_from_rfc3339(created)
                .expect("created")
                .with_timezone(&chrono::Utc);
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("seed");
        };
        mk(
            "00000000-0000-0000-0000-00000000000a",
            "2026-09-01T10:00:00+00:00",
        );
        mk(
            "00000000-0000-0000-0000-00000000000b",
            "2026-09-02T10:00:00+00:00",
        );
        mk(
            "00000000-0000-0000-0000-00000000000c",
            "2026-09-03T10:00:00+00:00",
        );
        mk(
            "00000000-0000-0000-0000-00000000000d",
            "2026-09-04T10:00:00+00:00",
        );
        mk(
            "00000000-0000-0000-0000-00000000000e",
            "2026-09-05T10:00:00+00:00",
        );
        mk(
            "00000000-0000-0000-0000-00000000000f",
            "2026-09-06T10:00:00+00:00",
        );
        mk(
            "00000000-0000-0000-0000-000000000010",
            "2026-09-06T10:00:00+00:00",
        );
        // A tombstoned NEWEST row — must never appear.
        mk(
            "00000000-0000-0000-0000-0000000000ff",
            "2026-09-07T10:00:00+00:00",
        );
        conn.execute(
            "UPDATE recordings SET deleted_at = '2026-09-07T11:00:00+00:00'
             WHERE id = '00000000-0000-0000-0000-0000000000ff'",
            [],
        )
        .expect("tombstone");

        // Release the pooled connection BEFORE the request — in-memory
        // pools are max_size=1, and the seed conn still being alive would
        // starve the handler's checkout (30s timeout → 500).
        drop(conn);

        // Page 1: limit 3 => [10 (tie, id DESC), f (tie), e], has_more, cursor.
        let (status, body) = req(&app, "GET", "/v1/recordings?limit=3", authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "page1: {body}");
        let arr = body["recordings"].as_array().expect("array");
        assert_eq!(arr.len(), 3);
        assert_eq!(
            arr[0]["id"], "00000000-0000-0000-0000-000000000010",
            "tie pair: id DESC"
        );
        assert_eq!(arr[1]["id"], "00000000-0000-0000-0000-00000000000f");
        assert_eq!(arr[2]["id"], "00000000-0000-0000-0000-00000000000e");
        assert_eq!(body["has_more"], true);
        let cursor = body["next_cursor"].as_str().expect("cursor").to_string();

        // Page 2 across the tie boundary: cursor is the SECOND tie row (f);
        // a timestamp-only cursor would re-serve or skip the pair.
        let (status, body) = req(
            &app,
            "GET",
            &format!("/v1/recordings?limit=3&cursor={cursor}"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "page2: {body}");
        let arr = body["recordings"].as_array().expect("array");
        assert_eq!(
            (
                arr[0]["id"].as_str().unwrap(),
                arr[1]["id"].as_str().unwrap(),
                arr[2]["id"].as_str().unwrap()
            ),
            (
                "00000000-0000-0000-0000-00000000000d",
                "00000000-0000-0000-0000-00000000000c",
                "00000000-0000-0000-0000-00000000000b"
            ),
            "page 2 must continue strictly below the (created_at, id) cursor"
        );
        assert_eq!(body["has_more"], true);
        let cursor2 = body["next_cursor"].as_str().expect("cursor2").to_string();

        // Page 3: last row (a), no more.
        let (status, body) = req(
            &app,
            "GET",
            &format!("/v1/recordings?limit=3&cursor={cursor2}"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "page3: {body}");
        let arr = body["recordings"].as_array().expect("array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "00000000-0000-0000-0000-00000000000a");
        assert_eq!(body["has_more"], false);
        assert!(body.get("next_cursor").is_none_or(|v| v.is_null()));

        // Tombstoned row never appeared: pages served exactly the 7 live
        // rows (3 + 3 + 1), asserted exhaustively by id above.
        assert_eq!(3 + 3 + 1, 7, "exactly the 7 live rows were served");

        // Malformed cursor → 400, not 500.
        let (status, _) = req(
            &app,
            "GET",
            "/v1/recordings?cursor=%%%not-base64%%%",
            authed(&app),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn recordings_list_orders_mixed_format_stamps_parsed_across_pages() {
        // codie's Critical: a string ORDER BY disagrees with a parsed
        // cursor predicate when created_at mixes RFC 3339 (T-format) and
        // legacy SQLite space-format stamps. Seed interleaved dates in
        // BOTH formats and assert the parsed order holds across a page
        // boundary — no skips, no duplicates.
        let app = test_app().await;
        let conn = app.db.conn().expect("conn");

        // Dates (oldest → newest): d1 < d2 < d3 < d4 < d5. d2/dd4 are
        // space-format; d1/d3/d5 are T-format. Correct parsed order:
        // d5, d4, d3, d2, d1 regardless of format.
        let mk = |id: &str, created: &str| {
            let mut rec = medical_core::types::recording::Recording::new(
                format!("{id}.wav"),
                std::path::PathBuf::new(),
            );
            rec.id = uuid::Uuid::parse_str(id).expect("uuid");
            // Raw insert: bypass the repo so the stamp lands verbatim
            // (RecordingsRepo would normalize through chrono).
            conn.execute(
                "INSERT INTO recordings (id, filename, audio_path, created_at, metadata)
                 VALUES (?1, ?2, '', ?3, '{}')",
                rusqlite::params![id, format!("{id}.wav"), created],
            )
            .expect("seed");
            rec
        };
        mk(
            "00000000-0000-0000-0000-00000000000a",
            "2026-09-01T10:00:00+00:00",
        ); // d1 T
        mk(
            "00000000-0000-0000-0000-00000000000b",
            "2026-09-02 10:00:00",
        ); // d2 SPACE
        mk(
            "00000000-0000-0000-0000-00000000000c",
            "2026-09-03T10:00:00+00:00",
        ); // d3 T
        mk(
            "00000000-0000-0000-0000-00000000000d",
            "2026-09-04 10:00:00",
        ); // d4 SPACE
        mk(
            "00000000-0000-0000-0000-00000000000e",
            "2026-09-05T10:00:00+00:00",
        ); // d5 T
        mk("00000000-0000-0000-0000-00000000000f", "not-a-timestamp"); // NULL-stamp row

        // Sanity: the string sort would place 'not-a-timestamp' and the
        // space-format rows LAST/WILDLY — the parsed sort must interleave
        // by actual date. (Guard against regression to ORDER BY created_at.)
        drop(conn);

        // Page 1 (limit 2): d5, d4 — the space-format d4 must sit in its
        // parsed position, NOT sink below d3 (string sort would return
        // d5, d3 because '2026-09-04 ...' < '2026-09-03T...' lexically?
        // No — '2026-09-04' > '2026-09-03' at the date prefix, but the
        // 'T' vs ' ' at position 10 flips same-day comparisons. The pin
        // is the CROSS-BOUNDARY walk below.)
        let (status, body) = req(&app, "GET", "/v1/recordings?limit=2", authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "page1: {body}");
        let arr = body["recordings"].as_array().expect("array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], "00000000-0000-0000-0000-00000000000e");
        assert_eq!(
            arr[1]["id"], "00000000-0000-0000-0000-00000000000d",
            "space-format d4 must interleave in parsed position, not sink"
        );
        assert_eq!(body["has_more"], true);
        let cursor = body["next_cursor"].as_str().expect("cursor").to_string();

        // Walk pages 2..N; collect every id; stop at null cursor.
        let mut seen = vec![
            "00000000-0000-0000-0000-00000000000e".to_string(),
            "00000000-0000-0000-0000-00000000000d".to_string(),
        ];
        let mut cur = cursor;
        loop {
            let (status, body) = req(
                &app,
                "GET",
                &format!("/v1/recordings?limit=2&cursor={cur}"),
                authed(&app),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "walk: {body}");
            let arr = body["recordings"].as_array().expect("array");
            if arr.is_empty() {
                break;
            }
            for r in arr {
                seen.push(r["id"].as_str().expect("id").to_string());
            }
            match body["next_cursor"].as_str() {
                Some(c) => cur = c.to_string(),
                None => break,
            }
        }

        // Parsed order: d5, d4, d3, d2, d1 — space-format rows interleave
        // by parsed date. The corrupt-stamp row (f) is EXCLUDED: it can't
        // be hydrated (parse_db_timestamp fails; sync drops it too), and
        // serving its id would create a phantom page slot. Pinned.
        assert_eq!(
            seen,
            vec![
                "00000000-0000-0000-0000-00000000000e".to_string(),
                "00000000-0000-0000-0000-00000000000d".to_string(),
                "00000000-0000-0000-0000-00000000000c".to_string(),
                "00000000-0000-0000-0000-00000000000b".to_string(),
                "00000000-0000-0000-0000-00000000000a".to_string(),
            ],
            "mixed-format stamps must interleave by parsed date; corrupt-stamp row excluded; no skips/dupes"
        );
        assert!(
            !seen.contains(&"00000000-0000-0000-0000-00000000000f".to_string()),
            "corrupt-stamp row must never be served"
        );
    }

    #[tokio::test]
    async fn recordings_list_requires_auth_and_clamps_limit() {
        let app = test_app().await;
        let (status, _) = req(&app, "GET", "/v1/recordings", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // limit=0 clamps to 1; limit=999 clamps to 100 (both 200, no panic).
        let (status, body) = req(&app, "GET", "/v1/recordings?limit=0", authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "limit=0: {body}");
        let (status, body) =
            req(&app, "GET", "/v1/recordings?limit=9999", authed(&app), None).await;
        assert_eq!(status, StatusCode::OK, "limit=9999: {body}");
    }

    #[tokio::test]
    async fn devices_self_revoke_invalidates_bearer() {
        let app = test_app().await;
        // Sanity: token works.
        let (status, _) = req(&app, "GET", "/v1/vocabulary", authed(&app), None).await;
        assert_eq!(status, StatusCode::OK);

        let (status, _) = req(&app, "POST", "/v1/devices/self", authed(&app), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // The same token now 401s everywhere (revocation is the boundary).
        let (status, _) = req(&app, "GET", "/v1/vocabulary", authed(&app), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn mobile_routes_require_auth() {
        // (method, uri) pairs — POST-only routes must be probed with POST;
        // axum answers 405 (not 401) for a wrong method before any handler.
        for (method, uri, body) in [
            ("POST", "/v1/recordings", Some(json!({"filename": "x.wav"}))),
            ("GET", "/v1/jobs/00000000-0000-0000-0000-000000000000", None),
            (
                "GET",
                "/v1/jobs/00000000-0000-0000-0000-000000000000/events",
                None,
            ),
            (
                "GET",
                "/v1/recordings/00000000-0000-0000-0000-000000000000/documents/soap",
                None,
            ),
            (
                "GET",
                "/v1/recordings/00000000-0000-0000-0000-000000000000/export?format=pdf&doc_type=soap",
                None,
            ),
            ("POST", "/v1/devices/self", None),
        ] {
            let app = test_app().await;
            let (status, _) = req(&app, method, uri, None, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "no bearer on {uri}");
        }
    }
}

/// Direct tests for `validate_generate_request` — the runtime-generic
/// validation core of the Wry-only generate route. The HTTP route itself is
/// merged only on Wry (the generation commands are `AppHandle<Wry>`-typed),
/// so these exercise the core against the same `ApiState` the router uses:
/// doc-type parse, peer-discussion required fields, recording visibility
/// (tombstones are 404), and soap's audio-presence 409.
mod generate_validation_tests {
    use super::super::mobile::{DocType, GenerateRequest, validate_generate_request};
    use super::*;
    use medical_core::types::recording::Recording;
    use medical_db::recordings::RecordingsRepo;
    use uuid::Uuid;

    async fn validate(
        app: &TestApp,
        id: &str,
        doc_type: &str,
        req: &GenerateRequest,
    ) -> Result<DocType, StatusCode> {
        validate_generate_request(&app.state, id, doc_type, req).await
    }

    /// Seed a recording whose `audio_path` is `audio` (None = a path that
    /// does not exist on disk — the no-audio case).
    fn seed_with_audio(app: &TestApp, audio: Option<std::path::PathBuf>) -> String {
        let conn = app.db.conn().expect("conn");
        let path = audio.unwrap_or_else(|| app._tmp.path().join("no-such-audio.wav"));
        let rec = Recording::new("consult.wav", path);
        RecordingsRepo::insert(&conn, &rec).expect("seed insert");
        rec.id.to_string()
    }

    fn peer_req() -> GenerateRequest {
        GenerateRequest {
            physician_name: Some("Dr. Smith".into()),
            specialty: Some("Cardiology".into()),
            reason: Some("chest pain review".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn unknown_doc_type_and_malformed_uuid_are_400() {
        let app = test_app().await;
        let id = seed_with_audio(&app, None);
        let err = validate(&app, &id, "nonsense", &GenerateRequest::default())
            .await
            .expect_err("unknown doc type");
        assert_eq!(err, StatusCode::BAD_REQUEST);

        let err = validate(&app, "not-a-uuid", "soap", &GenerateRequest::default())
            .await
            .expect_err("malformed uuid");
        assert_eq!(err, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn peer_discussion_requires_all_three_fields_nonblank() {
        let app = test_app().await;
        let id = seed_with_audio(&app, None);

        // Sanity: the complete request passes.
        let doc = validate(&app, &id, "peer_discussion", &peer_req())
            .await
            .expect("complete peer request is valid");
        assert_eq!(doc, DocType::PeerDiscussion);

        for blank in [None, Some("   ")] {
            for field in ["physician_name", "specialty", "reason"] {
                let mut req = peer_req();
                match field {
                    "physician_name" => req.physician_name = blank.map(String::from),
                    "specialty" => req.specialty = blank.map(String::from),
                    _ => req.reason = blank.map(String::from),
                }
                let err = validate(&app, &id, "peer_discussion", &req)
                    .await
                    .unwrap_err();
                assert_eq!(
                    err,
                    StatusCode::BAD_REQUEST,
                    "{field} = {blank:?} must reject"
                );
            }
        }
    }

    #[tokio::test]
    async fn unknown_and_tombstoned_recordings_are_404() {
        let app = test_app().await;
        // Well-formed uuid that was never created.
        let missing = Uuid::new_v4().to_string();
        let err = validate(&app, &missing, "synopsis", &GenerateRequest::default())
            .await
            .expect_err("unknown recording");
        assert_eq!(err, StatusCode::NOT_FOUND);

        // Tombstoned rows are invisible (same visibility rule as the
        // document/export handlers). Scoped so the pooled connection is
        // released before `validate` asks the pool for its own.
        let id = seed_with_audio(&app, None);
        {
            let conn = app.db.conn().expect("conn");
            let uuid = Uuid::parse_str(&id).expect("uuid");
            RecordingsRepo::soft_delete(&conn, &uuid).expect("tombstone");
        }
        let err = validate(&app, &id, "synopsis", &GenerateRequest::default())
            .await
            .expect_err("tombstoned recording");
        assert_eq!(err, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn soap_without_an_audio_file_on_disk_is_409() {
        let app = test_app().await;
        let id = seed_with_audio(&app, None);
        let err = validate(&app, &id, "soap", &GenerateRequest::default())
            .await
            .expect_err("no audio");
        // 409, not 404: the recording exists and is visible — the request
        // is unprocessable because process_recording can only fail without
        // audio.
        assert_eq!(err, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn soap_with_audio_passes_and_other_docs_skip_the_audio_check() {
        let tmp = tempfile::tempdir().expect("tmp");
        let audio = tmp.path().join("consult.wav");
        std::fs::write(&audio, b"RIFF").expect("write audio");

        let app = test_app().await;
        let with_audio = seed_with_audio(&app, Some(audio));
        let doc = validate(&app, &with_audio, "soap", &GenerateRequest::default())
            .await
            .expect("audio present");
        assert_eq!(doc, DocType::Soap);

        // Only soap runs the transcribe pipeline — the doc generators work
        // from an existing SOAP note, so they must NOT demand audio.
        let no_audio = seed_with_audio(&app, None);
        let doc = validate(&app, &no_audio, "synopsis", &GenerateRequest::default())
            .await
            .expect("synopsis has no audio requirement");
        assert_eq!(doc, DocType::Synopsis);
    }
}

/// The sharing-stop contract for the mobile event forwarders: listeners
/// registered by `attach_event_forwarders` must stop feeding the registry
/// once `detach_event_forwarders` runs — otherwise every sharing
/// stop→start cycle leaks two listeners that hold the dead registry and
/// fire on every progress event until the app exits.
mod forwarder_lifecycle_tests {
    use super::*;
    use tauri::Emitter as _;
    use uuid::Uuid;

    #[tokio::test]
    async fn forwarders_stop_updating_the_registry_after_detach() {
        let app = tauri::test::mock_app();
        let jobs = Arc::new(super::super::mobile::JobRegistry::new());
        let ids = super::super::mobile::attach_event_forwarders(app.handle(), &jobs);
        let rid = Uuid::new_v4().to_string();

        // Same wire shape the generation commands emit.
        let _ = app.emit(
            "generation-progress",
            json!({"type": "soap", "status": "started", "recording_id": rid, "progress": null}),
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(
            jobs.get(&rid).expect("forwarder drove the registry").stage,
            "generating_soap"
        );

        super::super::mobile::detach_event_forwarders(app.handle(), ids);

        let _ = app.emit(
            "generation-progress",
            json!({"type": "soap", "status": "completed", "recording_id": rid, "progress": null}),
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        // The snapshot stays stale — the detached listener must not fire.
        assert_eq!(
            jobs.get(&rid).expect("snapshot still cached").stage,
            "generating_soap",
            "a detached forwarder must not update the registry"
        );
    }
}

/// JobRegistry internals + the jobs SSE stream (2026-09-07 review item e):
/// `mark_if_current` supersession, `prune_terminal` eviction, poisoned-lock
/// recovery, and `GET /v1/jobs/{id}/events` — previously untested anywhere.
mod registry_internals_tests {
    use super::*;
    use crate::job_stages as stage;
    use futures_util::StreamExt;
    use uuid::Uuid;

    /// A registry entry with a fully controlled stamp (prune tests need
    /// backdated snapshots, which the live API can't produce).
    fn entry(
        seq: u64,
        stage_str: &str,
        updated_at: &str,
    ) -> (u64, super::super::mobile::JobSnapshot) {
        (
            seq,
            super::super::mobile::JobSnapshot {
                recording_id: "rid".to_string(),
                stage: stage_str.to_string(),
                error: None,
                updated_at: updated_at.to_string(),
            },
        )
    }

    #[test]
    fn mark_increments_sequences_and_get_returns_latest() {
        let jobs = super::super::mobile::JobRegistry::new();
        let s1 = jobs.mark("rid", stage::QUEUED, None);
        let s2 = jobs.mark("rid", stage::GENERATING_SOAP, None);
        assert!(s2 > s1, "sequences must be monotonic ({s1} → {s2})");
        let snap = jobs.get("rid").expect("snapshot present");
        assert_eq!(snap.stage, stage::GENERATING_SOAP);
        assert_eq!(snap.recording_id, "rid");
        assert!(jobs.get("other").is_none());
    }

    /// THE safety-net race: a terminal mark captured at queue time must be
    /// dropped when any newer mark landed since (a newer job for the same
    /// recording must not be clobbered by its slow predecessor) — and must
    /// APPLY when its snapshot is still the latest word.
    #[test]
    fn mark_if_current_is_gated_on_the_current_sequence() {
        let jobs = super::super::mobile::JobRegistry::new();

        // Queued at seq 1; live events moved on to seq 2.
        let queued_seq = jobs.mark("rid", stage::QUEUED, None);
        let generating_seq = jobs.mark("rid", stage::GENERATING_SOAP, None);

        // The queued-time safety net (completed @ the older seq) is
        // superseded and must not apply.
        jobs.mark_if_current("rid", queued_seq, stage::COMPLETED, None);
        assert_eq!(
            jobs.get("rid").expect("snapshot").stage,
            stage::GENERATING_SOAP,
            "a superseded terminal mark must not apply"
        );

        // With no newer mark since, the safety net applies — errors included.
        jobs.mark_if_current("rid", generating_seq, stage::FAILED, Some("boom".into()));
        let snap = jobs.get("rid").expect("snapshot");
        assert_eq!(snap.stage, stage::FAILED);
        assert_eq!(snap.error.as_deref(), Some("boom"));

        // An expect-seq for an EVICTED/never-marked entry inserts nothing.
        jobs.mark_if_current("ghost", 99, stage::COMPLETED, None);
        assert!(jobs.get("ghost").is_none());
    }

    /// Eviction: only TERMINAL stages past the cutoff leave; terminal-but-
    /// fresh, and non-terminal-no-matter-how-old, stay.
    #[test]
    fn prune_terminal_evicts_only_stale_terminal_entries() {
        let old = (chrono::Utc::now() - chrono::Duration::hours(25)).to_rfc3339();
        let fresh = chrono::Utc::now().to_rfc3339();
        let mut jobs = std::collections::HashMap::new();
        jobs.insert("stale-done".to_string(), entry(1, stage::COMPLETED, &old));
        jobs.insert("fresh-done".to_string(), entry(2, stage::COMPLETED, &fresh));
        jobs.insert("stale-running".to_string(), entry(3, stage::QUEUED, &old));
        jobs.insert("stale-failed".to_string(), entry(4, stage::FAILED, &old));

        let removed = super::super::mobile::prune_terminal(&mut jobs, chrono::Duration::hours(24));
        assert_eq!(removed, 2, "completed + failed past cutoff: {jobs:?}");
        assert!(!jobs.contains_key("stale-done"));
        assert!(!jobs.contains_key("stale-failed"));
        assert!(jobs.contains_key("fresh-done"), "fresh terminal stays");
        assert!(
            jobs.contains_key("stale-running"),
            "a stale NON-terminal entry must never be evicted"
        );
    }

    /// Poison recovery: a panic elsewhere while holding the registry lock
    /// must not silence later progress events.
    #[test]
    fn poisoned_lock_is_recovered_not_dropped() {
        let jobs = super::super::mobile::JobRegistry::new();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = jobs.inner.lock().unwrap();
            panic!("poison the registry lock");
        }));
        assert!(jobs.inner.is_poisoned());

        jobs.mark("rid", stage::QUEUED, None);
        assert_eq!(
            jobs.get("rid").expect("mark after poison lands").stage,
            stage::QUEUED
        );
    }

    /// The SSE stream: an unknown job yields an `unknown` snapshot frame,
    /// and later registry marks for THAT id stream as data frames (other
    /// ids are filtered out).
    #[tokio::test]
    async fn jobs_sse_streams_initial_snapshot_then_live_marks() {
        let app = test_app().await;
        let rid = Uuid::new_v4().to_string();

        let mut request = Request::builder()
            .method("GET")
            .uri(format!("/v1/jobs/{rid}/events"))
            .header("authorization", format!("Bearer {}", app.token))
            .body(Body::empty())
            .expect("request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let response = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("sse route");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.starts_with("text/event-stream")),
            "SSE content type"
        );

        let mut stream = response.into_body().into_data_stream();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("initial frame within 2s")
            .expect("frame present")
            .expect("frame ok");
        let first = String::from_utf8_lossy(&first);
        assert!(first.contains("unknown"), "unknown job first: {first}");

        // A mark for a DIFFERENT recording must not reach this stream…
        app.state
            .jobs
            .mark(&Uuid::new_v4().to_string(), stage::QUEUED, None);
        // …but a mark for ours does.
        app.state.jobs.mark(&rid, stage::QUEUED, None);
        let second = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("live frame within 2s")
            .expect("frame present")
            .expect("frame ok");
        let second = String::from_utf8_lossy(&second);
        assert!(
            second.contains(stage::QUEUED),
            "live mark streamed: {second}"
        );
        assert!(!second.contains("error"), "SSE never carries error text");
    }

    /// Regression test (#14): when the shared 64-slot broadcast channel overflows
    /// (`RecvError::Lagged`), `job_events_handler` must re-read `jobs.get(&rid)`
    /// and emit the latest terminal state (never losing `completed`/`failed`),
    /// while deduping lag caused purely by other recordings.
    #[tokio::test]
    async fn jobs_sse_recovers_terminal_state_on_broadcast_lag_and_dedups_unrelated_lag() {
        let app = test_app().await;
        let rid = Uuid::new_v4().to_string();

        let mut request = Request::builder()
            .method("GET")
            .uri(format!("/v1/jobs/{rid}/events"))
            .header("authorization", format!("Bearer {}", app.token))
            .body(Body::empty())
            .expect("request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let response = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("sse route");
        assert_eq!(response.status(), StatusCode::OK);

        let mut stream = response.into_body().into_data_stream();
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("initial frame")
            .expect("frame present")
            .expect("frame ok");
        assert!(String::from_utf8_lossy(&first).contains("unknown"));

        // Transition our recording to terminal `completed`, then flood 100
        // unrelated updates to evict our event from the 64-slot broadcast ring.
        app.state.jobs.mark(&rid, stage::COMPLETED, None);
        for _ in 0..100 {
            app.state
                .jobs
                .mark(&Uuid::new_v4().to_string(), stage::QUEUED, None);
        }

        let recovered = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
            .await
            .expect("lagged stream must still emit terminal completed snapshot")
            .expect("frame present")
            .expect("frame ok");
        let recovered = String::from_utf8_lossy(&recovered);
        assert!(
            recovered.contains(stage::COMPLETED),
            "expected recovered completed stage, got: {recovered}"
        );

        // Another 100 unrelated updates cause another Lagged error, but our
        // snapshot has NOT changed — no duplicate frame should be emitted.
        for _ in 0..100 {
            app.state
                .jobs
                .mark(&Uuid::new_v4().to_string(), stage::QUEUED, None);
        }
        let dup = tokio::time::timeout(std::time::Duration::from_millis(150), stream.next()).await;
        assert!(
            dup.is_err(),
            "unrelated broadcast lag must not re-emit an already-delivered snapshot"
        );
    }
}

/// Audio byte round-trip through the real router — the cross-crate
/// keychain-isolation proof. `medical_security` is compiled here as a
/// plain DEPENDENCY of this test binary (`cfg(test)` is false inside it),
/// and all keychain work happens on `spawn_blocking` threads inside the
/// handlers. If the global mock provider failed to cover cross-thread or
/// dependency-compiled paths, the keychain sentinel would panic (or, on a
/// machine with a real keychain, an access prompt would appear) and this
/// test would fail instead of silently passing.
mod audio_roundtrip_tests {
    use super::*;
    use axum::body::Body;
    use uuid::Uuid;

    /// Issue a raw-bytes request (the audio endpoints are not JSON).
    async fn req_raw(
        app: &TestApp,
        method: &str,
        uri: &str,
        bearer: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"));
        if !body.is_empty() {
            builder = builder.header("content-type", "application/octet-stream");
        }
        let mut request = builder.body(Body::from(body)).expect("request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let response = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 256 * 1024 * 1024)
            .await
            .expect("body");
        (status, bytes.to_vec())
    }

    fn seed_recording_with_empty_audio_path(app: &TestApp) -> String {
        let id = Uuid::new_v4();
        let conn = app.db.conn().expect("conn");
        conn.execute(
            "INSERT INTO recordings (id, filename, audio_path, created_at, metadata)
             VALUES (?1, ?2, '', ?3, '{}')",
            rusqlite::params![
                id.to_string(),
                format!("{id}.wav"),
                chrono::Utc::now().to_rfc3339()
            ],
        )
        .expect("seed recording");
        id.to_string()
    }

    #[tokio::test]
    async fn content_audio_put_get_roundtrip_via_mock_keychain() {
        // Lock discipline: the provider lock is a std::sync mutex. The mock
        // is installed synchronously and released before the (synchronous)
        // on-disk assertions; the request futures inside the block suspend
        // with the guard held, which is safe here ONLY because nothing on
        // the await path acquires PROVIDER_LOCK (the handlers take the
        // GLOBAL_PROVIDER RwLock read at most — no test lock). If a future
        // change routes the audio handlers through KeychainMockGuard, this
        // bracketing must be revisited: holding this guard across an await
        // that nests a second provider-lock acquisition would deadlock the
        // suite.

        // Phase A (no provider installed): build the app and seed the row.
        let app = test_app().await;
        let id = seed_recording_with_empty_audio_path(&app);

        let plaintext: Vec<u8> = b"RIFF....WAVEfmt fixture-bytes".to_vec();
        let uri = format!("/v1/content/audio/{id}");

        // Phase B (provider installed): PUT plaintext WAV-shaped bytes; the
        // handler encrypts them at rest via the global mock provider
        // (spawn_blocking thread).
        {
            let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCCu8; 32]);
            let (status, _) = req_raw(&app, "PUT", &uri, &app.token, plaintext.clone()).await;
            assert_eq!(status, StatusCode::CREATED, "first PUT must create");

            // Second PUT is first-write-wins 409.
            let (status, _) = req_raw(&app, "PUT", &uri, &app.token, plaintext.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT, "second PUT must 409");

            // GET returns the original plaintext: decrypt on another
            // spawn_blocking thread under the same global mock.
            let (status, body) = req_raw(&app, "GET", &uri, &app.token, Vec::new()).await;
            assert_eq!(status, StatusCode::OK, "GET must return the audio");
            assert_eq!(body, plaintext, "round-trip must return original bytes");
        }

        // Phase C (no provider installed): the stored artifact is still
        // encrypted at rest (FE1 magic) — a pure filesystem assertion.
        let stored = app._tmp.path().join("recordings").join(format!("{id}.enc"));
        let on_disk = std::fs::read(&stored).expect("stored artifact");
        assert!(
            on_disk.starts_with(medical_security::file_crypto::MAGIC),
            "stored audio must be encrypted at rest"
        );
        assert_ne!(on_disk, plaintext, "ciphertext must differ from plaintext");

        // Phase D (Stage02 B1a ServerPut): the durable evidence state must
        // exist and be FINALIZED with full-AEAD evidence recorded against
        // the uploaded bytes — the row binding and the evidence landed
        // atomically through the same guarded publication. Also: the 409
        // retry in Phase B must NOT have leaked a pending reservation.
        {
            use medical_db::audio_artifacts::{
                AudioArtifactsRepo, AudioLifecycle, AudioObligation, AudioPlacement,
                EvidenceCategory, VerifiedAeadEvidence,
            };
            let conn = app.db.conn().expect("conn");
            let rec = Uuid::parse_str(&id).expect("seed id is a uuid");
            let state = AudioArtifactsRepo::state(&conn, &rec)
                .expect("artifact state query")
                .expect("server PUT must leave finalized evidence state");
            assert_eq!(state.obligation, AudioObligation::Required);
            assert_eq!(state.placement, AudioPlacement::RequiredHere);
            assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
            assert_eq!(state.evidence_category, EvidenceCategory::ServerPut);
            let sha = state
                .ciphertext_sha256
                .as_ref()
                .expect("finalized state carries ciphertext sha256");
            let expected = VerifiedAeadEvidence::from_fully_authenticated_ciphertext(&on_disk)
                .ciphertext_sha256;
            let expected_hex = expected
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            assert_eq!(
                sha, &expected_hex,
                "recorded evidence must hash the actual on-disk ciphertext"
            );
            assert_eq!(
                state.ciphertext_len,
                Some(on_disk.len() as u64),
                "recorded length must match the on-disk ciphertext"
            );
            assert!(
                AudioArtifactsRepo::pending_reservations(&conn)
                    .expect("pending reservations query")
                    .is_empty(),
                "no pending reservation may survive the PUT/409 sequence"
            );
        }
    }

    #[tokio::test]
    async fn mobile_create_then_audio_put_finalizes_and_drains_reservation() {
        // Stage02 B1a end-to-end: mobile POST /v1/recordings leaves a
        // pending `mobile_receive` reservation; uploading the audio via
        // the shared content PUT must FINALIZE verified evidence AND drain
        // that marker — while OTHER recordings' pending markers survive.
        let app = test_app().await;

        // Our row via the real mobile create handler.
        let (status, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({"filename": "mobile-consult.wav", "duration_seconds": 12.0})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create: {body}");
        let id = body["id"].as_str().expect("id").to_string();

        // A second row that never uploads — its marker must SURVIVE the PUT.
        let (status, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({"filename": "never-uploads.wav"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "second create: {body}");
        let other_id = body["id"].as_str().expect("id").to_string();

        {
            let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCFu8; 32]);
            let (status, _) = req_raw(
                &app,
                "PUT",
                &format!("/v1/content/audio/{id}"),
                &app.token,
                b"RIFF....WAVEfmt mobile-bytes".to_vec(),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "audio PUT must create");
        }

        use medical_db::audio_artifacts::{AudioArtifactsRepo, AudioLifecycle, EvidenceCategory};
        let conn = app.db.conn().expect("conn");
        let rec = uuid::Uuid::parse_str(&id).expect("id uuid");
        let state = AudioArtifactsRepo::state(&conn, &rec)
            .expect("state query")
            .expect("PUT must leave evidence state");
        assert_eq!(state.lifecycle, AudioLifecycle::Finalized);
        assert_eq!(state.evidence_category, EvidenceCategory::ServerPut);

        let pending = AudioArtifactsRepo::pending_reservations(&conn).expect("pending");
        assert!(
            !pending.iter().any(|r| r.recording_id == rec),
            "the uploaded recording's mobile_receive marker must be drained"
        );
        assert!(
            pending
                .iter()
                .any(|r| r.recording_id == uuid::Uuid::parse_str(&other_id).unwrap()),
            "the never-uploaded recording's marker must survive"
        );
    }

    #[tokio::test]
    async fn content_audio_get_after_provider_scope_ends_panics_not_real_keychain() {
        // Negative concurrency scope (repo-auditor condition 5): a worker
        // that runs AFTER the provider scope ends must fail fast via the
        // sentinel — never silently fall through to the real OS keychain.
        //
        // The panic is asserted in a DEDICATED SPAWNED PROCESS, not
        // in-process while any test lock is held: this test binary runs
        // 300+ tests in parallel that freely install/clear the global
        // provider, so an in-process "no provider" assertion could race a
        // sibling test's install and flake (or, if guarded with the
        // provider lock, recreate the lock-ordering hazard this suite just
        // eliminated). The child is this same test executable invoked with
        // a marker env var; argv[0] and RUST_TEST_THREADS keep the harness
        // detection active, so with no provider installed in the fresh
        // child process its keychain call must panic via the sentinel.
        let blob = {
            let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xCDu8; 32]);
            medical_security::file_crypto::encrypt_bytes_in_memory(b"RIFF").expect("encrypt")
        };
        super::post_scope_probe::assert_decrypt_panics_in_child(&blob);
    }

    /// #6-HIGH-4: `POST /v1/content/sync` accepts `purged: Vec<PurgedRef>`
    /// from clients and tombstones matching live rows on the server so
    /// offline-deleted-then-purged client recordings propagate cleanly.
    #[tokio::test]
    async fn content_sync_push_applies_client_purged_refs() {
        let app = super::test_app().await;
        let rec_id = uuid::Uuid::new_v4();
        let rec = medical_core::types::recording::Recording::new(
            "client-purged.wav",
            std::path::PathBuf::from("/tmp/client-purged.wav"),
        );
        let mut rec = rec;
        rec.id = rec_id;
        rec.updated_at = Some(
            chrono::DateTime::parse_from_rfc3339("2026-06-01T10:00:00Z")
                .unwrap()
                .with_timezone(&chrono::Utc),
        );
        {
            let conn = app.db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        let (status, body) = super::req(
            &app,
            "POST",
            "/v1/content/sync",
            Some(&app.token),
            Some(serde_json::json!({
                "recordings": [],
                "purged": [{
                    "id": rec_id.to_string(),
                    "purged_at": "2026-06-01T12:00:00+00:00"
                }]
            })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "body: {body}");

        let conn = app.db.conn().expect("conn");
        assert!(
            medical_db::recordings::RecordingsRepo::get_by_id_active(&conn, &rec_id).is_err(),
            "server copy must be tombstoned by client purge ref"
        );
        let deleted_at: Option<String> = conn
            .query_row(
                "SELECT deleted_at FROM recordings WHERE id = ?1",
                [rec_id.to_string()],
                |r| r.get(0),
            )
            .expect("row exists as tombstone");
        assert!(deleted_at.is_some(), "server row tombstoned");
    }

    /// #6-LOW-11: `GET /v1/content/audio/{id}` rejects trashed recordings
    /// (404) and returns 503 while `ArtifactAccess::Mutation` is held so audio
    /// reads never race with `shred_and_unlink`.
    #[tokio::test]
    async fn content_audio_get_rejects_trashed_and_respects_artifact_guard() {
        let app = super::test_app().await;
        let rec_dir = app.state.data_dir.join("recordings");
        std::fs::create_dir_all(&rec_dir).expect("recordings dir");
        let audio = rec_dir.join("served.wav");
        std::fs::write(&audio, b"RIFF plaintext audio").expect("write audio");

        let rec = medical_core::types::recording::Recording::new("served.wav", audio);
        let rec_id = rec.id;
        {
            let conn = app.db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        // 1. Holding exclusive Mutation guard returns 503 Service Unavailable.
        {
            let _guard = medical_db::ownership::try_acquire_artifact_guard(
                &app.state.data_dir,
                medical_db::ownership::ArtifactAccess::Mutation,
            )
            .expect("mutation guard");
            let (status, _) = super::req(
                &app,
                "GET",
                &format!("/v1/content/audio/{rec_id}"),
                Some(&app.token),
                None,
            )
            .await;
            assert_eq!(
                status,
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "busy artifact guard must return 503"
            );
        }

        // 2. Soft-deleted (trashed) recording returns 404 Not Found.
        {
            let conn = app.db.conn().expect("conn");
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &rec_id)
                .expect("soft delete");
        }
        let (status, _) = super::req(
            &app,
            "GET",
            &format!("/v1/content/audio/{rec_id}"),
            Some(&app.token),
            None,
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::NOT_FOUND,
            "trashed recording must return 404 on audio GET"
        );
    }

    /// Regression test (P0-7): when another actor holds the artifact mutation
    /// guard (or a 0-byte placeholder already exists while the guard is held),
    /// `content_audio_put_handler` must NOT unlink the target file and MUST
    /// cancel its own pending reservation on failure.
    #[tokio::test]
    async fn content_audio_put_under_busy_guard_preserves_target_and_cancels_reservation() {
        let app = test_app().await;
        let rec_id = Uuid::new_v4();
        {
            let conn = app.db.conn().expect("conn");
            let mut rec = medical_core::types::recording::Recording::new(
                "busy-put.wav",
                std::path::PathBuf::new(),
            );
            rec.id = rec_id;
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        // Simulate an active in-flight writer holding the artifact mutation
        // guard and owning a 0-byte placeholder at `{rec_id}.enc`.
        let rec_dir = crate::commands::resolve_recordings_dir(&app.db, &app.state.data_dir)
            .expect("resolve recordings dir");
        std::fs::create_dir_all(&rec_dir).expect("mkdir");
        let target = rec_dir.join(format!("{rec_id}.enc"));
        std::fs::write(&target, b"").expect("seed 0-byte placeholder");

        {
            let _guard = medical_db::ownership::try_acquire_artifact_guard(
                &app.state.data_dir,
                medical_db::ownership::ArtifactAccess::Mutation,
            )
            .expect("acquire mutation guard");

            let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xAAu8; 32]);
            let (status, _) = req_raw(
                &app,
                "PUT",
                &format!("/v1/content/audio/{rec_id}"),
                &app.token,
                b"RIFF....WAVEfmt concurrent".to_vec(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "busy artifact guard must return 503 Service Unavailable for competing PUT"
            );
        }

        // The competing PUT must NOT have unlinked the active writer's 0-byte
        // placeholder AND must have cancelled its own pending reservation.
        assert!(
            target.exists(),
            "competing PUT blocked by mutation guard must not unlink target placeholder"
        );
        let conn = app.db.conn().expect("conn");
        assert!(
            medical_db::audio_artifacts::AudioArtifactsRepo::pending_reservations(&conn)
                .expect("pending reservations")
                .is_empty(),
            "failed pre-publish PUT must cancel its reservation"
        );
    }

    /// Regression test (#12): `content_audio_get_handler` must resolve custom
    /// `storage_path` via `&conn` (never checking out a second pooled DB
    /// connection). Even when 7 of the 8 `r2d2` pool connections are held,
    /// `GET /v1/content/audio/{id}` succeeds with 200 OK instead of deadlocking
    /// or falling back to `data_dir/recordings` and returning a false 403.
    #[tokio::test]
    async fn content_audio_get_uses_single_pool_conn_with_custom_storage_path() {
        let app = test_app().await;
        let custom_dir = tempfile::tempdir().expect("custom storage dir");
        let audio_path = custom_dir.path().join("custom-served.wav");
        let expected = b"RIFF custom storage plaintext audio".to_vec();
        std::fs::write(&audio_path, &expected).expect("write audio");

        let rec_id = Uuid::new_v4();
        {
            let conn = app.db.conn().expect("conn");
            let mut cfg = medical_db::settings::SettingsRepo::load_config(&conn).expect("cfg");
            cfg.storage_path = Some(custom_dir.path().to_string_lossy().into_owned());
            medical_db::settings::SettingsRepo::save_config(&conn, &cfg).expect("save cfg");

            let mut rec =
                medical_core::types::recording::Recording::new("custom-served.wav", audio_path);
            rec.id = rec_id;
            medical_db::recordings::RecordingsRepo::insert(&conn, &rec).expect("insert");
        }

        // `test_app()` opens an in-memory SQLite pool with max_size = 1.
        // Any re-entrant `db.conn()` checkout inside `content_audio_get_handler`
        // (such as the old `resolve_recordings_dir(&db, &data_dir)` call) would
        // deadlock the 1-slot pool until timeout and fall back to
        // `data_dir/recordings`, returning a false 403 Forbidden for the custom
        // `storage_path` file above.
        let _mock = crate::testutil::KeychainMockGuard::fixed_db_key([0xBBu8; 32]);
        let (status, body) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            req_raw(
                &app,
                "GET",
                &format!("/v1/content/audio/{rec_id}"),
                &app.token,
                Vec::new(),
            ),
        )
        .await
        .expect("single-conn audio GET must not deadlock the r2d2 pool");
        assert_eq!(
            status,
            StatusCode::OK,
            "custom storage_path audio GET must succeed on a single pool slot (no false 403)"
        );
        assert_eq!(body, expected);
    }

    /// Regression tests (P2-18b + P1-30):
    /// - `PUT /v1/vocabulary/{id}` duplicate `find_text` returns 409 Conflict.
    /// - `POST /v1/vocabulary/upsert` updates an existing `find_text` without 409.
    /// - `POST /v1/context-templates/rename` returns 409 on target collision and
    ///   404 when source is missing.
    /// - `POST /v1/context-templates/delete` returns 404 when missing.
    #[tokio::test]
    async fn vocab_update_conflict_upsert_and_template_rename_delete_status_codes() {
        let app = test_app().await;

        // Seed two vocab entries.
        let (st, first) = req(
            &app,
            "POST",
            "/v1/vocabulary",
            authed(&app),
            Some(json!({ "find_text": "htn", "replacement": "hypertension" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, second) = req(
            &app,
            "POST",
            "/v1/vocabulary",
            authed(&app),
            Some(json!({ "find_text": "dm2", "replacement": "type 2 diabetes" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let second_id = second["id"].as_str().expect("id");

        // Updating entry 2 to collide with entry 1's `find_text` -> 409 Conflict (not 500).
        let (st, _) = req(
            &app,
            "PUT",
            &format!("/v1/vocabulary/{second_id}"),
            authed(&app),
            Some(json!({ "find_text": "htn", "replacement": "high blood pressure" })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::CONFLICT,
            "duplicate find_text on vocab update must return 409"
        );

        // Upsert route updates existing `htn` cleanly without 409.
        let (st, upserted) = req(
            &app,
            "POST",
            "/v1/vocabulary/upsert",
            authed(&app),
            Some(json!({ "find_text": "htn", "replacement": "essential hypertension" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(upserted["id"], first["id"]);
        assert_eq!(upserted["replacement"], "essential hypertension");

        // Seed two context templates.
        let (st, _) = req(
            &app,
            "POST",
            "/v1/context-templates/upsert",
            authed(&app),
            Some(json!({ "name": "Cardio", "body": "chest pain workup" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _) = req(
            &app,
            "POST",
            "/v1/context-templates/upsert",
            authed(&app),
            Some(json!({ "name": "Neuro", "body": "headache workup" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Rename onto an existing name -> 409 Conflict.
        let (st, _) = req(
            &app,
            "POST",
            "/v1/context-templates/rename",
            authed(&app),
            Some(json!({ "old_name": "Cardio", "new_name": "Neuro" })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // Rename missing template -> 404 Not Found.
        let (st, _) = req(
            &app,
            "POST",
            "/v1/context-templates/rename",
            authed(&app),
            Some(json!({ "old_name": "DoesNotExist", "new_name": "Other" })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Delete missing template -> 404 Not Found.
        let (st, _) = req(
            &app,
            "POST",
            "/v1/context-templates/delete",
            authed(&app),
            Some(json!({ "name": "DoesNotExist" })),
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }

    /// Regression test (P1-19 server leg): `GET /v1/content/sync` must preserve
    /// legacy SQLite space-format `updated_at` verbatim so clients' composite
    /// cursors match overflow rows on page 2+.
    #[tokio::test]
    async fn content_sync_pull_preserves_raw_legacy_space_format_updated_at() {
        let app = test_app().await;
        let rec_id = Uuid::new_v4();
        let legacy_ts = "2026-09-03 10:00:00";
        {
            let conn = app.db.conn().expect("conn");
            conn.execute(
                "INSERT INTO recordings (id, filename, created_at, updated_at, processing_status)
                 VALUES (?1, 'legacy-pull.wav', ?2, ?2, 'completed')",
                rusqlite::params![rec_id.to_string(), legacy_ts],
            )
            .expect("insert legacy row");
        }
        let (st, body) = req(&app, "GET", "/v1/content/sync", authed(&app), None).await;
        assert_eq!(st, StatusCode::OK);
        let recs = body["recordings"].as_array().expect("recordings");
        let rec = recs
            .iter()
            .find(|r| r["id"].as_str() == Some(&rec_id.to_string()))
            .expect("legacy recording present");
        assert_eq!(
            rec["updated_at"].as_str(),
            Some(legacy_ts),
            "pull response must preserve raw space-format updated_at"
        );
    }
}

// ── Peer-IP gate & single-auth regression tests (Sprint 1 Items 3 & 6) ──────

mod peer_ip_gate_tests {
    use super::*;
    use std::net::IpAddr;

    fn peer(addr: &str) -> SocketAddr {
        addr.parse().expect("valid SocketAddr")
    }

    #[test]
    fn tailscale_and_loopback_ip_classifier_covers_all_ranges_and_v4_mapped_v6() {
        for allowed in [
            "127.0.0.1",
            "127.0.0.99",
            "127.255.255.254",
            "::1",
            "100.64.0.0",
            "100.64.0.1",
            "100.100.100.100",
            "100.127.255.255",
            "fd7a:115c:a1e0::1",
            "fd7a:115c:a1e0:ab12:4843:cd96:6258:b240",
            "::ffff:127.0.0.1",
            "::ffff:100.64.0.1",
            "::ffff:100.127.255.254",
        ] {
            let ip: IpAddr = allowed.parse().expect("parse ip");
            assert!(
                super::super::is_tailscale_or_loopback_ip(ip),
                "expected allowed peer IP: {allowed}"
            );
        }

        for rejected in [
            "192.168.1.50",
            "10.0.0.5",
            "172.16.0.10",
            "172.31.255.254",
            "169.254.1.1",
            "100.63.255.255",
            "100.128.0.0",
            "8.8.8.8",
            "0.0.0.0",
            "::",
            "fd00::1",
            "fd7a:115c:a1e1::1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:192.168.1.50",
            "::ffff:10.0.0.1",
            "::ffff:100.63.255.255",
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = rejected.parse().expect("parse ip");
            assert!(
                !super::super::is_tailscale_or_loopback_ip(ip),
                "expected rejected peer IP: {rejected}"
            );
        }
    }

    #[tokio::test]
    async fn phi_routes_reject_lan_and_missing_connect_info_with_403() {
        let app = test_app().await;
        let rec_id = uuid::Uuid::new_v4().to_string();
        let phi_endpoints: &[(&str, String)] = &[
            ("GET", "/v1/content/sync".into()),
            ("POST", "/v1/content/sync".into()),
            ("GET", "/v1/content/sync/meta".into()),
            ("GET", "/v1/content/events".into()),
            ("GET", format!("/v1/content/audio/{rec_id}")),
            ("PUT", format!("/v1/content/audio/{rec_id}")),
            ("GET", "/v1/recordings".into()),
            ("POST", "/v1/recordings".into()),
            ("GET", format!("/v1/recordings/{rec_id}/documents/soap")),
            ("PUT", format!("/v1/recordings/{rec_id}/documents/soap")),
            (
                "GET",
                format!("/v1/recordings/{rec_id}/export?format=pdf&doc_type=soap"),
            ),
            ("GET", format!("/v1/jobs/{rec_id}")),
            ("GET", format!("/v1/jobs/{rec_id}/events")),
        ];

        for bad_peer in [
            Some(peer("192.168.1.50:54321")),
            Some(peer("10.0.0.5:54321")),
            Some(peer("172.16.0.10:54321")),
            Some(peer("[fd00::1]:54321")),
            Some(peer("[::ffff:192.168.1.50]:54321")),
            None, // fail closed when ConnectInfo is absent
        ] {
            for (method, uri) in phi_endpoints {
                let (status, body) =
                    req_with_peer(&app, method, uri, authed(&app), None, bad_peer).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "PHI route {method} {uri} must 403 for peer {bad_peer:?}, got {status} ({body})"
                );
                assert!(
                    body.as_str()
                        .is_some_and(|s| s.contains("Tailscale or loopback")),
                    "403 body must carry PHI-safe transport message on {method} {uri}: {body}"
                );
            }
        }
    }

    #[tokio::test]
    async fn phi_routes_allow_loopback_and_tailscale_v4_v6_and_mapped_peers() {
        let app = test_app().await;

        for allowed_peer in [
            peer("127.0.0.1:50000"),
            peer("[::1]:50000"),
            peer("100.64.0.1:50000"),
            peer("[fd7a:115c:a1e0::1]:50000"),
            peer("[::ffff:127.0.0.1]:50000"),
            peer("[::ffff:100.64.0.1]:50000"),
        ] {
            for uri in [
                "/v1/content/sync/meta",
                "/v1/content/sync",
                "/v1/recordings",
            ] {
                let (status, body) =
                    req_with_peer(&app, "GET", uri, authed(&app), None, Some(allowed_peer)).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "PHI route GET {uri} must allow peer {allowed_peer}, got {status} ({body})"
                );
            }
        }
    }

    #[tokio::test]
    async fn non_phi_routes_remain_reachable_over_lan() {
        let app = test_app().await;
        let lan = Some(peer("192.168.1.50:54321"));

        for uri in [
            "/v1/vocabulary",
            "/v1/context-templates",
            "/v1/user-dictionary",
            "/v1/condition-chips",
        ] {
            let (status, body) = req_with_peer(&app, "GET", uri, authed(&app), None, lan).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "non-PHI route GET {uri} must stay reachable on LAN, got {status} ({body})"
            );
        }

        // Self-revocation is also non-PHI and must stay reachable on LAN,
        // revoking ONLY the calling client (leaving a second paired client intact).
        let second = app.tokens.issue("second-client").expect("issue second");
        let (status, _) =
            req_with_peer(&app, "POST", "/v1/devices/self", authed(&app), None, lan).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        // First client's token is now revoked…
        let (status, _) =
            req_with_peer(&app, "GET", "/v1/vocabulary", authed(&app), None, lan).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // …while the second client's token remains valid.
        let (status, _) = req_with_peer(
            &app,
            "GET",
            "/v1/vocabulary",
            Some(second.token.as_str()),
            None,
            lan,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn lan_rejection_on_phi_routes_runs_before_auth_fail_limiter() {
        let app = test_app().await;
        let lan = Some(peer("192.168.1.50:54321"));

        // Hammer a PHI route from LAN with forged tokens more times than the
        // 5-slot fail-limiter budget: every request must immediately 403 and
        // must NOT drain the auth bucket for legitimate peers.
        for _ in 0..8 {
            let (status, _) = req_with_peer(
                &app,
                "GET",
                "/v1/content/sync/meta",
                Some("forged"),
                None,
                lan,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }

        // A loopback probe with a bad token still gets an honest 401 (not 429).
        let (status, _) = req(&app, "GET", "/v1/content/sync/meta", Some("forged"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn generate_route_middleware_stack_enforces_peer_ip_gate() {
        // Mirrors `spawn()`'s route_layer stack on `/v1/recordings/{id}/generate/{doc_type}`
        // using a stub handler so MockRuntime tests verify the exact middleware wiring.
        let router = Router::new()
            .route(
                "/v1/recordings/{id}/generate/{doc_type}",
                axum::routing::post(|| async { StatusCode::ACCEPTED }),
            )
            .route_layer(axum::middleware::from_fn(
                super::super::require_tailscale_or_loopback_peer,
            ));

        let rid = uuid::Uuid::new_v4();
        let uri = format!("/v1/recordings/{rid}/generate/soap");

        let mut lan_req = Request::builder()
            .method("POST")
            .uri(&uri)
            .body(Body::empty())
            .expect("req");
        lan_req
            .extensions_mut()
            .insert(ConnectInfo(peer("192.168.1.50:54321")));
        let lan_resp = router.clone().oneshot(lan_req).await.expect("resp");
        assert_eq!(lan_resp.status(), StatusCode::FORBIDDEN);

        let mut ts_req = Request::builder()
            .method("POST")
            .uri(&uri)
            .body(Body::empty())
            .expect("req");
        ts_req
            .extensions_mut()
            .insert(ConnectInfo(peer("100.64.0.1:54321")));
        let ts_resp = router.oneshot(ts_req).await.expect("resp");
        assert_eq!(ts_resp.status(), StatusCode::ACCEPTED);
    }
}

/// Child-process leg of
/// [`super::audio_roundtrip_tests::content_audio_get_after_provider_scope_ends_panics_not_real_keychain`].
///
/// The parent spawns this binary with `FERRISCRIBE_POST_SCOPE_PROBE=<hex>`
/// and `--exact post_scope_decrypt_child`. The child decrypts the blob with
/// NO provider installed (fresh process, none ever set) inside
/// catch_unwind: exit 0 proves the sentinel panicked the call; any other
/// outcome (no panic → OS keychain reachable, or decrypt error) fails the
/// child and thus the parent. The blob is synthetic fixture bytes ("RIFF"
/// plaintext), passed as hex so no secret-bearing file is ever written.
mod post_scope_probe {
    use std::process::Command;

    pub(super) fn assert_decrypt_panics_in_child(blob: &[u8]) {
        let exe = std::env::current_exe().expect("current exe");
        let out = Command::new(exe)
            .arg("--exact")
            .arg("sharing_vocab_api::route_tests::post_scope_probe::post_scope_decrypt_child")
            .env("FERRISCRIBE_POST_SCOPE_PROBE", hex::encode(blob))
            .env("RUST_TEST_THREADS", "1")
            .output()
            .expect("spawn probe child");
        assert!(
            out.status.success(),
            "probe child must exit 0 (sentinel panic caught, not OS keychain): {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn post_scope_decrypt_child() {
        let Some(hex_blob) = std::env::var_os("FERRISCRIBE_POST_SCOPE_PROBE") else {
            // Direct/normal invocation (no marker): nothing to probe.
            return;
        };
        let blob = hex::decode(hex_blob.to_string_lossy().as_bytes()).expect("probe blob hex");
        let panicked = std::panic::catch_unwind(|| {
            // No provider was ever installed in this fresh process; the
            // harness detection must route this to the fail-fast sentinel.
            let _ = medical_security::file_crypto::decrypt_bytes(&blob);
        })
        .is_err();
        assert!(
            panicked,
            "post-scope decrypt must panic via the sentinel, not the OS keychain"
        );
    }
}

mod sse_revocation_tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    async fn open_sse(app: &TestApp, uri: &str, bearer: &str) -> axum::body::BodyDataStream {
        let mut request = Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .expect("sse request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let resp = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("sse response");
        assert_eq!(resp.status(), StatusCode::OK, "SSE open failed for {uri}");
        resp.into_body().into_data_stream()
    }

    async fn next_chunk_str(stream: &mut axum::body::BodyDataStream) -> Option<String> {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("SSE stream chunk must arrive within 2s")?;
        let bytes = frame.expect("SSE frame bytes");
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn admin_revoke_immediately_closes_all_four_sse_streams_without_disrupting_peer() {
        let app = test_app().await;
        let client_a = app.tokens.issue("laptop-a").expect("issue A");
        let client_b = app.tokens.issue("laptop-b").expect("issue B");

        let mut a_content = open_sse(&app, "/v1/content/events", &client_a.token).await;
        let mut a_chips = open_sse(&app, "/v1/condition-chips/events", &client_a.token).await;
        let mut a_dict = open_sse(&app, "/v1/user-dictionary/events", &client_a.token).await;
        let mut a_job = open_sse(&app, "/v1/jobs/rec-rev/events", &client_a.token).await;
        let mut b_content = open_sse(&app, "/v1/content/events", &client_b.token).await;

        // Drain initial handshake events on all streams.
        assert!(
            next_chunk_str(&mut a_content)
                .await
                .unwrap()
                .contains("connected")
        );
        assert!(
            next_chunk_str(&mut a_chips)
                .await
                .unwrap()
                .contains("connected")
        );
        assert!(
            next_chunk_str(&mut a_dict)
                .await
                .unwrap()
                .contains("connected")
        );
        assert!(
            next_chunk_str(&mut a_job)
                .await
                .unwrap()
                .contains("unknown")
        );
        assert!(
            next_chunk_str(&mut b_content)
                .await
                .unwrap()
                .contains("connected")
        );

        // Revoke Client A -> all 4 of A's open streams must close promptly.
        app.tokens.revoke(client_a.id).expect("revoke client A");

        assert_eq!(
            next_chunk_str(&mut a_content).await,
            None,
            "content SSE must close on revoke"
        );
        assert_eq!(
            next_chunk_str(&mut a_chips).await,
            None,
            "chips SSE must close on revoke"
        );
        assert_eq!(
            next_chunk_str(&mut a_dict).await,
            None,
            "dict SSE must close on revoke"
        );
        assert_eq!(
            next_chunk_str(&mut a_job).await,
            None,
            "job SSE must close on revoke"
        );

        // Unrevoked Client B stays live and receives subsequent broadcasts.
        let _ = app.state.content_changed_tx.send("rec-1".into());
        let b_msg = next_chunk_str(&mut b_content)
            .await
            .expect("peer B stream must remain open");
        assert!(b_msg.contains("changed"));
    }

    #[tokio::test]
    async fn self_revoke_endpoint_immediately_closes_open_sse_stream() {
        let app = test_app().await;
        let mobile = app.tokens.issue("iphone").expect("issue mobile");

        let mut job_stream = open_sse(&app, "/v1/jobs/rec-self/events", &mobile.token).await;
        assert!(
            next_chunk_str(&mut job_stream)
                .await
                .unwrap()
                .contains("unknown")
        );

        let (status, _) = req(&app, "POST", "/v1/devices/self", Some(&mobile.token), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);

        assert_eq!(
            next_chunk_str(&mut job_stream).await,
            None,
            "POST /v1/devices/self must immediately close the device's open SSE stream"
        );
    }
}

mod realtime_sse_and_sync_tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    async fn open_sse(app: &TestApp, uri: &str, bearer: &str) -> axum::body::BodyDataStream {
        let mut request = Request::builder()
            .method("GET")
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .expect("sse request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let resp = app
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("sse response");
        assert_eq!(resp.status(), StatusCode::OK, "SSE open failed for {uri}");
        resp.into_body().into_data_stream()
    }

    async fn next_chunk_str(stream: &mut axum::body::BodyDataStream) -> Option<String> {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("SSE stream chunk must arrive within 2s")?;
        let bytes = frame.expect("SSE frame bytes");
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn server_local_commands_notify_live_chips_dictionary_and_content_streams() {
        use tauri::Manager as _;
        let (state, recording_id) =
            crate::commands::generation::test_helpers::build_test_state_with_recording(
                Default::default(),
                "Synthetic transcript",
            )
            .await;
        let app = test_app_with_db(Arc::clone(&state.db)).await;
        // Use the same notifier/handle bridge installed by spawn_with_tls.
        *state.vocab_api.write().await = Some(super::super::VocabApiHandle {
            server: tokio::spawn(async {}),
            notifier: super::super::SharingChangeNotifier {
                content_changed_tx: app.state.content_changed_tx.clone(),
                chips_changed_tx: app.state.chips_changed_tx.clone(),
                dict_changed_tx: app.state.dict_changed_tx.clone(),
            },
            detach: Box::new(|| {}),
        });
        app._app.manage(state);
        let mut chips = open_sse(&app, "/v1/condition-chips/events", &app.token).await;
        let mut dict = open_sse(&app, "/v1/user-dictionary/events", &app.token).await;
        let mut content = open_sse(&app, "/v1/content/events", &app.token).await;
        for stream in [&mut chips, &mut dict, &mut content] {
            assert!(next_chunk_str(stream).await.unwrap().contains("connected"));
        }
        let added = crate::commands::conditions::add_condition_chip(
            app._app.state(),
            "Synthetic condition".into(),
        )
        .await
        .unwrap();
        assert!(
            next_chunk_str(&mut chips)
                .await
                .unwrap()
                .contains("changed")
        );
        let chip = added
            .iter()
            .find(|chip| chip.text == "Synthetic condition")
            .unwrap();
        crate::commands::conditions::increment_condition_chip_use(
            app._app.state(),
            chip.text.clone(),
        )
        .await
        .unwrap();
        assert!(
            next_chunk_str(&mut chips)
                .await
                .unwrap()
                .contains("changed")
        );
        crate::commands::conditions::remove_condition_chip(app._app.state(), chip.text.clone())
            .await
            .unwrap();
        assert!(
            next_chunk_str(&mut chips)
                .await
                .unwrap()
                .contains("changed")
        );
        assert!(
            crate::commands::user_dictionary::user_dict_add(
                app._app.state(),
                "syntheticword".into()
            )
            .await
            .unwrap()
        );
        assert!(next_chunk_str(&mut dict).await.unwrap().contains("changed"));
        assert!(
            !crate::commands::user_dictionary::user_dict_add(
                app._app.state(),
                "syntheticword".into()
            )
            .await
            .unwrap()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(80), dict.next())
                .await
                .is_err()
        );
        assert!(
            crate::commands::user_dictionary::user_dict_remove(
                app._app.state(),
                "syntheticword".into()
            )
            .await
            .unwrap()
        );
        assert!(next_chunk_str(&mut dict).await.unwrap().contains("changed"));
        let id = uuid::Uuid::parse_str(&recording_id).unwrap();
        {
            let conn = app.db.conn().unwrap();
            medical_db::recordings::RecordingsRepo::soft_delete(&conn, &id).unwrap();
        }
        crate::commands::recordings::restore_recording(app._app.state(), recording_id)
            .await
            .unwrap();
        assert!(
            next_chunk_str(&mut content)
                .await
                .unwrap()
                .contains("changed")
        );
        let conn = app.db.conn().unwrap();
        assert!(medical_db::recordings::RecordingsRepo::get_by_id_active(&conn, &id).is_ok());
    }

    #[tokio::test]
    async fn edit_coordinator_post_commit_hook_drives_live_content_sse_and_suppresses_replay() {
        use crate::edit_coordinator::{RegisterRequest, SaveOutcome, TrustedContext};
        use medical_core::types::recording::Recording;
        use medical_db::content_identity::{ContentField, ContentIdentityRepo};
        use medical_db::recordings::RecordingsRepo;
        use uuid::Uuid;

        let app = test_app().await;
        let rec = Recording::new("visit.wav", std::path::PathBuf::new());
        let rec_id = rec.id;
        {
            let conn = app.db.conn().unwrap();
            RecordingsRepo::insert(&conn, &rec).unwrap();
        }
        let snap = {
            let conn = app.db.conn().unwrap();
            ContentIdentityRepo::snapshot(&conn, &rec_id).unwrap()
        };

        // Wire the same post-commit callback that `spawn_with_tls` installs.
        let content_tx = app.state.content_changed_tx.clone();
        app.state
            .edit_coordinator
            .set_on_commit(Some(Arc::new(move |id: &str| {
                let _ = content_tx.send(id.to_string());
            })));

        let mut content_sse = open_sse(&app, "/v1/content/events", &app.token).await;
        assert!(
            next_chunk_str(&mut content_sse)
                .await
                .unwrap()
                .contains("connected")
        );

        let ctx = TrustedContext {
            webview_label: "main".into(),
        };
        let session = app
            .state
            .edit_coordinator
            .begin_session(&ctx)
            .await
            .unwrap();

        // 1. Ordinary commit -> emits SSE `changed`.
        let op1 = Uuid::new_v4();
        app.state
            .edit_coordinator
            .register_operation(
                &ctx,
                RegisterRequest {
                    operation_id: op1,
                    app_epoch: session.app_epoch,
                    session_id: session.session_id,
                    recording_id: rec_id,
                    incarnation: snap.incarnation,
                    field: ContentField::SoapNote,
                    sequence: "1".into(),
                    expected_generation: "0".into(),
                    value: "Updated SOAP body".into(),
                },
            )
            .await
            .unwrap();
        let save1 = app
            .state
            .edit_coordinator
            .save_operation(&ctx, &op1)
            .await
            .unwrap();
        assert!(matches!(save1, SaveOutcome::Applied(_)));
        let msg1 = next_chunk_str(&mut content_sse)
            .await
            .expect("commit must broadcast SSE changed");
        assert!(msg1.contains("changed"));

        // 2. Exact replay of already-committed op1 -> must NOT broadcast a second time.
        let replay = app
            .state
            .edit_coordinator
            .save_operation(&ctx, &op1)
            .await
            .unwrap();
        assert!(matches!(replay, SaveOutcome::Replayed(_)));
        let no_replay_ev =
            tokio::time::timeout(Duration::from_millis(120), content_sse.next()).await;
        assert!(
            no_replay_ev.is_err(),
            "replayed edit must not emit a duplicate SSE broadcast"
        );

        // 3. Backend-owned flush of a newly registered pending op -> commits and broadcasts SSE `changed`.
        let op2 = Uuid::new_v4();
        app.state
            .edit_coordinator
            .register_operation(
                &ctx,
                RegisterRequest {
                    operation_id: op2,
                    app_epoch: session.app_epoch,
                    session_id: session.session_id,
                    recording_id: rec_id,
                    incarnation: snap.incarnation,
                    field: ContentField::SoapNote,
                    sequence: "2".into(),
                    expected_generation: "1".into(),
                    value: "Flushed SOAP body".into(),
                },
            )
            .await
            .unwrap();
        let report = app
            .state
            .edit_coordinator
            .flush(&ctx, Some(session.session_id))
            .await;
        assert!(report.all_settled());
        let msg2 = next_chunk_str(&mut content_sse)
            .await
            .expect("backend flush commit must broadcast SSE changed");
        assert!(msg2.contains("changed"));

        // A stale generation conflicts without committing or notifying peers.
        let conflict = Uuid::new_v4();
        app.state
            .edit_coordinator
            .register_operation(
                &ctx,
                RegisterRequest {
                    operation_id: conflict,
                    app_epoch: session.app_epoch,
                    session_id: session.session_id,
                    recording_id: rec_id,
                    incarnation: snap.incarnation,
                    field: ContentField::SoapNote,
                    sequence: "3".into(),
                    expected_generation: "0".into(),
                    value: "Conflicting synthetic body".into(),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            app.state
                .edit_coordinator
                .save_operation(&ctx, &conflict)
                .await
                .unwrap(),
            SaveOutcome::Conflict { .. }
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(120), content_sse.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn lagged_content_and_condition_chip_sse_streams_emit_coalesced_changed() {
        let app = test_app().await;
        let mut content_sse = open_sse(&app, "/v1/content/events", &app.token).await;
        let mut chips_sse = open_sse(&app, "/v1/condition-chips/events", &app.token).await;

        assert!(
            next_chunk_str(&mut content_sse)
                .await
                .unwrap()
                .contains("connected")
        );
        assert!(
            next_chunk_str(&mut chips_sse)
                .await
                .unwrap()
                .contains("connected")
        );

        // Overflow both ring buffers (32 for content, 16 for chips) before polling.
        for i in 0..80 {
            let _ = app.state.content_changed_tx.send(format!("rec-{i}"));
            let _ = app.state.chips_changed_tx.send(());
        }

        let content_msg = next_chunk_str(&mut content_sse)
            .await
            .expect("lagged content stream must emit coalesced changed");
        assert!(content_msg.contains("changed"));

        let chips_msg = next_chunk_str(&mut chips_sse)
            .await
            .expect("lagged chips stream must emit coalesced changed");
        assert!(chips_msg.contains("changed"));
    }

    #[tokio::test]
    async fn condition_chips_sync_suppresses_noop_broadcast_and_filters_expired_tombstones() {
        let app = test_app().await;
        let mut chips_sse = open_sse(&app, "/v1/condition-chips/events", &app.token).await;
        assert!(
            next_chunk_str(&mut chips_sse)
                .await
                .unwrap()
                .contains("connected")
        );

        let now = chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let chip = medical_core::types::condition_chip::ConditionChip {
            id: medical_core::types::condition_chip::deterministic_id("Hypertension"),
            text: "Hypertension".into(),
            sort_order: 0,
            use_count: 1,
            updated_at: now.clone(),
            deleted_at: None,
        };
        let expired_tombstone = medical_core::types::condition_chip::ConditionChip {
            id: medical_core::types::condition_chip::deterministic_id("AncientDeleted"),
            text: "AncientDeleted".into(),
            sort_order: 1,
            use_count: 0,
            updated_at: "2020-01-01T00:00:00.000Z".into(),
            deleted_at: Some("2020-01-01T00:00:00.000Z".into()),
        };

        // 1. First push with new active chip + expired tombstone -> inserts active chip,
        //    drops expired tombstone, and emits ONE SSE `changed`.
        let (status, body) = req(
            &app,
            "POST",
            "/v1/condition-chips/sync",
            Some(&app.token),
            Some(serde_json::to_value(vec![chip.clone(), expired_tombstone.clone()]).unwrap()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let returned: Vec<medical_core::types::condition_chip::ConditionChip> =
            serde_json::from_value(body).unwrap();
        assert!(returned.iter().any(|c| c.text == "Hypertension"));
        assert!(
            !returned.iter().any(|c| c.text == "AncientDeleted"),
            "expired (>365d) incoming tombstone must be ignored before merging"
        );
        assert!(
            next_chunk_str(&mut chips_sse)
                .await
                .expect("first changing sync must broadcast")
                .contains("changed")
        );

        // 2. Identical re-push -> no-op merge must NOT broadcast SSE `changed`.
        let (status2, _) = req(
            &app,
            "POST",
            "/v1/condition-chips/sync",
            Some(&app.token),
            Some(serde_json::to_value(vec![chip, expired_tombstone]).unwrap()),
        )
        .await;
        assert_eq!(status2, StatusCode::OK);
        let noop_ev = tokio::time::timeout(Duration::from_millis(120), chips_sse.next()).await;
        assert!(
            noop_ev.is_err(),
            "no-op condition-chips sync must suppress SSE broadcast"
        );
    }
}

// ---------------------------------------------------------------------------
// U5: Production generate route hardening (sanitized errors, 409 dedup, caps)
// ---------------------------------------------------------------------------

mod mobile_generate_route_hardening_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    async fn test_app_with_generate(
        dispatch: super::super::mobile::GenerateDispatchFn<tauri::test::MockRuntime>,
    ) -> TestApp {
        let mut app = test_app().await;
        let gen_router =
            super::super::mobile::generate_route_with_dispatch(app.state.clone(), dispatch);
        app.router = super::super::attach_generate_route(app.router, app.state.clone(), gen_router);
        app
    }

    #[tokio::test]
    async fn generate_route_deduplicates_uuid_spellings() {
        let release = Arc::new(tokio::sync::Notify::new());
        let release_dispatch = Arc::clone(&release);
        let dispatch: super::super::mobile::GenerateDispatchFn<tauri::test::MockRuntime> =
            Arc::new(move |_app, _rid, _doc, _req| {
                let release = Arc::clone(&release_dispatch);
                Box::pin(async move {
                    release.notified().await;
                    Ok("applied".into())
                })
            });
        let app = test_app_with_generate(dispatch).await;
        let (_, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({ "filename": "visit.wav" })),
        )
        .await;
        let id = uuid::Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
        let uri = format!("/v1/recordings/{id}/generate/synopsis");
        assert_eq!(
            req(&app, "POST", &uri, authed(&app), Some(json!({})))
                .await
                .0,
            StatusCode::ACCEPTED
        );
        for alias in [id.to_string().to_uppercase(), id.simple().to_string()] {
            let uri = format!("/v1/recordings/{alias}/generate/synopsis");
            let status = req(&app, "POST", &uri, authed(&app), Some(json!({})))
                .await
                .0;
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "alternate spelling of the same recording must share the in-flight claim"
            );
        }
        release.notify_one();
    }

    #[tokio::test]
    async fn generate_route_keeps_claim_until_dispatch_returns() {
        use tauri::Emitter as _;
        let release = Arc::new(tokio::sync::Notify::new());
        let release_dispatch = Arc::clone(&release);
        let started = Arc::new(tokio::sync::Notify::new());
        let started_dispatch = Arc::clone(&started);
        let dispatch: super::super::mobile::GenerateDispatchFn<tauri::test::MockRuntime> =
            Arc::new(move |app, rid, _doc, _req| {
                let release = Arc::clone(&release_dispatch);
                let started = Arc::clone(&started_dispatch);
                Box::pin(async move {
                    // SOAP emits generation completion before the enclosing
                    // pipeline finishes its awaited post-processing.
                    app.emit(
                        "generation-progress",
                        crate::commands::generation::GenerationProgress {
                            recording_id: rid,
                            doc_type: "soap".into(),
                            status: crate::job_stages::COMPLETED.into(),
                            progress: None,
                        },
                    )
                    .unwrap();
                    started.notify_one();
                    release.notified().await;
                    Ok("applied".into())
                })
            });
        let app = test_app_with_generate(dispatch).await;
        let (_, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({ "filename": "visit.wav" })),
        )
        .await;
        let uri = format!(
            "/v1/recordings/{}/generate/synopsis",
            body["id"].as_str().unwrap()
        );
        assert_eq!(
            req(&app, "POST", &uri, authed(&app), Some(json!({})))
                .await
                .0,
            StatusCode::ACCEPTED
        );
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .unwrap();
        let status = req(&app, "POST", &uri, authed(&app), Some(json!({})))
            .await
            .0;
        release.notify_one();
        assert_eq!(
            status,
            StatusCode::CONFLICT,
            "terminal progress must not release an HTTP dispatch that is still running"
        );
    }

    #[tokio::test]
    async fn generate_route_finishes_after_nonterminal_progress_and_sanitizes_free_text() {
        use tauri::Emitter as _;
        for progress in [
            None,
            Some(crate::job_stages::STATUS_STARTED),
            Some("failed: Synthetic Patient diagnosis from /Volumes/Clinic/private-note.txt"),
        ] {
            let dispatch: super::super::mobile::GenerateDispatchFn<tauri::test::MockRuntime> =
                Arc::new(move |app, rid, _doc, _req| {
                    Box::pin(async move {
                        if let Some(status) = progress {
                            app.emit(
                                "generation-progress",
                                crate::commands::generation::GenerationProgress {
                                    recording_id: rid,
                                    doc_type: "synopsis".into(),
                                    status: status.into(),
                                    progress: None,
                                },
                            )
                            .unwrap();
                        }
                        Err(medical_core::error::AppError::Other(
                            "Synthetic Patient diagnosis from /Volumes/Clinic/private-note.txt"
                                .into(),
                        ))
                    })
                });
            let app = test_app_with_generate(dispatch).await;
            let (_, body) = req(
                &app,
                "POST",
                "/v1/recordings",
                authed(&app),
                Some(json!({ "filename": "visit.wav" })),
            )
            .await;
            let id = body["id"].as_str().unwrap();
            let uri = format!("/v1/recordings/{id}/generate/synopsis");
            assert_eq!(
                req(&app, "POST", &uri, authed(&app), Some(json!({})))
                    .await
                    .0,
                StatusCode::ACCEPTED
            );
            let snap = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let snap = app.state.jobs.get(id).unwrap();
                    if snap.stage == crate::job_stages::FAILED {
                        break snap;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("dispatch error must finish the job even after progress");
            let error = snap.error.unwrap();
            assert!(
                !error.contains("Synthetic Patient") && !error.contains("/Volumes/"),
                "arbitrary backend text must not be exposed in job errors: {error}"
            );
            assert_eq!(
                req(&app, "POST", &uri, authed(&app), Some(json!({})))
                    .await
                    .0,
                StatusCode::ACCEPTED,
                "failed dispatch must release the recording for retry"
            );
        }
    }

    #[tokio::test]
    async fn generate_route_sanitizes_dispatch_failure_and_rejects_duplicate_inflight_with_409() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_for_dispatch = Arc::clone(&gate);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_dispatch = Arc::clone(&calls);

        let dispatch: super::super::mobile::GenerateDispatchFn<tauri::test::MockRuntime> = Arc::new(
            move |_app, _rid, _doc, _req| {
                let gate = Arc::clone(&gate_for_dispatch);
                let call_no = calls_for_dispatch.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if call_no == 0 {
                        gate.notified().await;
                        Err(medical_core::error::AppError::Other(
                            "SQLITE_BUSY: SELECT transcript FROM /Users/alice/Patient_Jane_Doe.wav SSN: 123-45-6789"
                                .into(),
                        ))
                    } else {
                        Ok("applied".into())
                    }
                })
            },
        );

        let app = test_app_with_generate(dispatch).await;
        let (status, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({ "filename": "visit.wav" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let rec_id = body["id"].as_str().unwrap().to_string();
        let gen_uri = format!("/v1/recordings/{rec_id}/generate/synopsis");

        // Middleware parity: LAN peer rejected with 403, missing bearer rejected with 401.
        let lan_peer: SocketAddr = "192.168.1.55:44000".parse().unwrap();
        let (lan_status, _) = req_with_peer(
            &app,
            "POST",
            &gen_uri,
            authed(&app),
            Some(json!({})),
            Some(lan_peer),
        )
        .await;
        assert_eq!(lan_status, StatusCode::FORBIDDEN);
        let (unauth_status, _) = req(&app, "POST", &gen_uri, None, Some(json!({}))).await;
        assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

        // 1. First generate claim succeeds with 202 Accepted.
        let (s1, _) = req(&app, "POST", &gen_uri, authed(&app), Some(json!({}))).await;
        assert_eq!(s1, StatusCode::ACCEPTED);

        // 2. Concurrent duplicate generate while in flight returns 409 Conflict
        //    and does not spawn a second dispatch.
        let (s2, _) = req(&app, "POST", &gen_uri, authed(&app), Some(json!({}))).await;
        assert_eq!(
            s2,
            StatusCode::CONFLICT,
            "duplicate in-flight mobile generation must be rejected with 409"
        );
        tokio::task::yield_now().await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 3. Release first dispatch -> returns raw SQL/path/SSN error; JobRegistry
        //    must store a sanitized message with none of those fragments.
        gate.notify_one();
        let mut final_snap = Value::Null;
        for _ in 0..40 {
            let (st, snap) = req(
                &app,
                "GET",
                &format!("/v1/jobs/{rec_id}"),
                authed(&app),
                None,
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            if snap["stage"].as_str() == Some("failed") {
                final_snap = snap;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(
            final_snap["stage"].as_str(),
            Some("failed"),
            "job should reach failed stage: {final_snap}"
        );
        let err_msg = final_snap["error"].as_str().unwrap_or("");
        assert!(!err_msg.is_empty(), "sanitized failure label should exist");
        for forbidden in [
            "SQLITE_BUSY",
            "SELECT",
            "/Users/",
            "Jane_Doe",
            "123-45-6789",
        ] {
            assert!(
                !err_msg.contains(forbidden),
                "raw error fragment `{forbidden}` leaked into JobRegistry: {err_msg}"
            );
        }

        // 4. Once terminal, a fresh generate request can claim the recording again.
        let (s3, _) = req(&app, "POST", &gen_uri, authed(&app), Some(json!({}))).await;
        assert_eq!(s3, StatusCode::ACCEPTED);
        let mut completed = false;
        for _ in 0..40 {
            let (_, snap) = req(
                &app,
                "GET",
                &format!("/v1/jobs/{rec_id}"),
                authed(&app),
                None,
            )
            .await;
            if snap["stage"].as_str() == Some("completed") {
                completed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            completed,
            "second generation after terminal failure should complete"
        );
    }

    #[tokio::test]
    async fn create_recording_and_generate_request_enforce_field_caps() {
        let dispatch: super::super::mobile::GenerateDispatchFn<tauri::test::MockRuntime> =
            Arc::new(|_app, _rid, _doc, _req| Box::pin(async { Ok("applied".into()) }));
        let app = test_app_with_generate(dispatch).await;

        // Oversized patient_name (>256 chars) -> 400.
        let (status, _) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({
                "filename": "visit.wav",
                "patient_name": "A".repeat(257),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Exact 256-char patient_name -> 201.
        let (status, body) = req(
            &app,
            "POST",
            "/v1/recordings",
            authed(&app),
            Some(json!({
                "filename": "visit.wav",
                "patient_name": "B".repeat(256),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let rec_id = body["id"].as_str().unwrap().to_string();

        // Oversized GenerateRequest.context (>50_000 chars) -> 400.
        let (status, _) = req(
            &app,
            "POST",
            &format!("/v1/recordings/{rec_id}/generate/synopsis"),
            authed(&app),
            Some(json!({ "context": "x".repeat(50_001) })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Oversized short text field (>1_000 chars) -> 400.
        let (status, _) = req(
            &app,
            "POST",
            &format!("/v1/recordings/{rec_id}/generate/referral"),
            authed(&app),
            Some(json!({ "specialty": "s".repeat(1_001) })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Oversized patient_context (>50_000 serialized bytes) -> 400.
        let (status, _) = req(
            &app,
            "POST",
            &format!("/v1/recordings/{rec_id}/generate/synopsis"),
            authed(&app),
            Some(json!({
                "patient_context": {
                    "prior_soap_notes": ["n".repeat(50_001)]
                }
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

// ---------------------------------------------------------------------------
// U6: Single-tx merge+purge atomicity, purge-ledger SSE, null clear round-trip
// ---------------------------------------------------------------------------

mod content_sync_atomicity_and_clear_tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    async fn open_content_sse(app: &TestApp) -> axum::body::BodyDataStream {
        let mut request = Request::builder()
            .method("GET")
            .uri("/v1/content/events")
            .header("authorization", format!("Bearer {}", app.token))
            .body(Body::empty())
            .expect("request");
        request
            .extensions_mut()
            .insert(ConnectInfo(loopback_peer()));
        let resp = app.router.clone().oneshot(request).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body().into_data_stream()
    }

    async fn next_chunk(stream: &mut axum::body::BodyDataStream) -> Option<String> {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("SSE chunk within 2s")?;
        Some(String::from_utf8_lossy(&frame.expect("frame")).into_owned())
    }

    #[tokio::test]
    async fn content_sync_push_atomic_rollback_ledger_sse_and_null_clear_roundtrip() {
        let app = test_app().await;
        let mut sse = open_content_sse(&app).await;
        assert!(next_chunk(&mut sse).await.unwrap().contains("connected"));

        // 1. Atomic rollback: install trigger failing purge-ledger insert AFTER
        //    recording merge runs inside the single IMMEDIATE transaction.
        let rolled_back_id = uuid::Uuid::new_v4();
        let purge_id = uuid::Uuid::new_v4();
        {
            let conn = app.db.conn().unwrap();
            conn.execute_batch(
                "CREATE TRIGGER fail_purge_push
                 BEFORE INSERT ON purged_recordings
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated purge failure');
                 END;",
            )
            .unwrap();
        }
        let (status, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(json!({
                "recordings": [{
                    "id": rolled_back_id.to_string(),
                    "filename": "rollback.wav",
                    "duration_seconds": 12.0,
                    "created_at": "2026-08-01T10:00:00Z",
                    "updated_at": "2026-08-01T10:00:00Z",
                    "deleted_at": null,
                    "patient_name": null,
                    "file_size_bytes": null,
                    "stt_provider": null,
                    "ai_provider": null,
                    "fields": {
                        "soap_note": {
                            "value": "Should Roll Back",
                            "updated_at": "2026-08-01T10:00:00Z",
                            "origin_device": "client-1"
                        }
                    }
                }],
                "purged": [{
                    "id": purge_id.to_string(),
                    "purged_at": "2026-08-01T10:05:00Z"
                }]
            })),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        {
            let conn = app.db.conn().unwrap();
            assert!(
                medical_db::recordings::RecordingsRepo::get_by_id(&conn, &rolled_back_id).is_err(),
                "recording merge must roll back when purge fails in the same tx"
            );
            conn.execute_batch("DROP TRIGGER fail_purge_push").unwrap();
        }

        // 2. First purge-ledger delivery for an unseen recording broadcasts SSE `changed`.
        let purge_payload = json!({
            "recordings": [],
            "purged": [{
                "id": purge_id.to_string(),
                "purged_at": "2026-08-01T10:05:00Z"
            }]
        });
        let (s_first, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(purge_payload.clone()),
        )
        .await;
        assert_eq!(s_first, StatusCode::OK);
        assert!(
            next_chunk(&mut sse)
                .await
                .expect("first purge-ledger change must broadcast SSE")
                .contains("changed")
        );

        // 3. Identical replay of the same purge-ledger ref suppresses SSE broadcast.
        let (s_replay, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(purge_payload),
        )
        .await;
        assert_eq!(s_replay, StatusCode::OK);
        let replay_ev = tokio::time::timeout(Duration::from_millis(120), sse.next()).await;
        assert!(
            replay_ev.is_err(),
            "identical purge replay must not emit spurious SSE event"
        );

        // 4. Null clear round-trip: push non-empty soap_note at T1, then null at T2 > T1.
        let rec_id = uuid::Uuid::new_v4();
        let (s_init, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(json!({
                "recordings": [{
                    "id": rec_id.to_string(),
                    "filename": "clear.wav",
                    "duration_seconds": 5.0,
                    "created_at": "2026-08-01T10:00:00Z",
                    "updated_at": "2026-08-01T10:00:00Z",
                    "deleted_at": null,
                    "patient_name": null,
                    "file_size_bytes": null,
                    "stt_provider": null,
                    "ai_provider": null,
                    "fields": {
                        "soap_note": {
                            "value": "Draft SOAP",
                            "updated_at": "2026-08-01T10:00:00Z",
                            "origin_device": "client-1"
                        }
                    }
                }],
                "purged": []
            })),
        )
        .await;
        assert_eq!(s_init, StatusCode::OK);
        assert!(next_chunk(&mut sse).await.unwrap().contains("changed"));

        let (s_clear, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(json!({
                "recordings": [{
                    "id": rec_id.to_string(),
                    "filename": "clear.wav",
                    "duration_seconds": 5.0,
                    "created_at": "2026-08-01T10:00:00Z",
                    "updated_at": "2026-08-01T11:00:00Z",
                    "deleted_at": null,
                    "patient_name": null,
                    "file_size_bytes": null,
                    "stt_provider": null,
                    "ai_provider": null,
                    "fields": {
                        "soap_note": {
                            "value": null,
                            "updated_at": "2026-08-01T11:00:00Z",
                            "origin_device": "client-2"
                        }
                    }
                }],
                "purged": []
            })),
        )
        .await;
        assert_eq!(s_clear, StatusCode::OK);
        assert!(next_chunk(&mut sse).await.unwrap().contains("changed"));
        {
            let conn = app.db.conn().unwrap();
            let rec = medical_db::recordings::RecordingsRepo::get_by_id(&conn, &rec_id).unwrap();
            assert_eq!(rec.soap_note, None, "null field clear must apply via LWW");
        }
    }

    /// H3: Multi-peer delayed offline purge propagation — Client A purges X
    /// offline at `T1`, Peer B edits Y at `T2 > T1`, Client C pulls (advancing
    /// cursor to `T2`), then Client A reconnects and pushes `PurgedRef(X, T1)`.
    /// When Client C next pulls with `since = T2`, the server's
    /// `content_sync_pull_handler` (using `purged_since_recorded`) MUST still
    /// deliver `PurgedRef(X, T1)` so Client C converges.
    #[tokio::test]
    async fn h3_delayed_offline_purge_push_propagates_to_peer_with_newer_pull_cursor() {
        let app = test_app().await;
        let rec_x = uuid::Uuid::new_v4();
        let rec_y = uuid::Uuid::new_v4();
        let t1 = "2026-08-01T10:00:01Z";
        let t2 = "2026-08-01T10:00:05Z";

        // Seed X (created earlier) and Y (edited at T2) on the server.
        let (s_seed, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(json!({
                "recordings": [
                    {
                        "id": rec_x.to_string(),
                        "filename": "x.wav",
                        "duration_seconds": 10.0,
                        "created_at": "2026-08-01T09:00:00Z",
                        "updated_at": "2026-08-01T09:00:00Z",
                        "deleted_at": null,
                        "patient_name": null,
                        "file_size_bytes": null,
                        "stt_provider": null,
                        "ai_provider": null,
                        "fields": {}
                    },
                    {
                        "id": rec_y.to_string(),
                        "filename": "y.wav",
                        "duration_seconds": 10.0,
                        "created_at": "2026-08-01T09:00:00Z",
                        "updated_at": t2,
                        "deleted_at": null,
                        "patient_name": null,
                        "file_size_bytes": null,
                        "stt_provider": null,
                        "ai_provider": null,
                        "fields": {}
                    }
                ],
                "purged": []
            })),
        )
        .await;
        assert_eq!(s_seed, StatusCode::OK);

        // Client C pulls and advances its pull cursor to `t2`.
        let (s_pull1, p1) = req(&app, "GET", "/v1/content/sync", authed(&app), None).await;
        assert_eq!(s_pull1, StatusCode::OK);
        assert_eq!(p1["recordings"].as_array().unwrap().len(), 2);

        // Client A reconnects later and pushes its offline purge of X with the
        // OLDER logical timestamp `t1 < t2`.
        let (s_push_purge, _) = req(
            &app,
            "POST",
            "/v1/content/sync",
            authed(&app),
            Some(json!({
                "recordings": [],
                "purged": [{
                    "id": rec_x.to_string(),
                    "purged_at": t1
                }]
            })),
        )
        .await;
        assert_eq!(s_push_purge, StatusCode::OK);

        // Client C pulls with `since = t2` (strictly newer than `t1`).
        let (s_pull2, p2) = req(
            &app,
            "GET",
            &format!("/v1/content/sync?since={t2}"),
            authed(&app),
            None,
        )
        .await;
        assert_eq!(s_pull2, StatusCode::OK);
        let purged = p2["purged"].as_array().expect("purged array");
        assert!(
            purged.iter().any(|entry| {
                entry["id"].as_str() == Some(&rec_x.to_string())
                    && entry["purged_at"].as_str() == Some(t1)
            }),
            "H3: delayed offline purge (t1 < since) must still be delivered via arrival watermark, got: {p2}"
        );
    }
}
