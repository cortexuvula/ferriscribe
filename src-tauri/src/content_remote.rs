//! HTTP client for the office server's `/v1/content/*` API.
//!
//! This is the client side of the content-sync feature: when a paired
//! connection is present, the content-sync Tauri commands route through here
//! instead of the local repo so the server stays the canonical source of
//! truth across machines.
//!
//! # Transport security gate
//!
//! Unlike [`crate::conditions_remote::ConditionsRemote`], which will fall
//! back to a LAN address, this client routes **exclusively over Tailscale**.
//! The [`ContentRemote::from`] constructor returns `None` when
//! `conn.tailscale` is absent — there is no LAN fallback. This is deliberate:
//! content sync carries PHI (transcripts, SOAP notes, ...) and must only
//! traverse the encrypted tailnet, never the LAN broadcast domain.
//!
//! # HIPAA note
//!
//! No transcript / SOAP / referral / letter / chat / audio content is ever
//! logged by this module. Logging is restricted to counts, IDs, and byte
//! lengths. The wire payload itself (request and response bodies) is handled
//! by `reqwest`'s JSON and byte decoders and never stringified for logs.

use std::sync::Arc;
use std::time::Duration;

use medical_core::error::{AppError, AppResult};
use medical_db::content_sync::{MergeConflict, PurgedRef, SyncRecording};

use crate::commands::sharing::PairedConnection;
use crate::office_api_client::{
    OfficeApiClient, RemoteError, RemoteResult, ServiceErrorProfile, SseEventStream,
};

pub(crate) use crate::office_api_client::is_valid_tailscale_host;

const CONTENT_PROFILE: ServiceErrorProfile = ServiceErrorProfile {
    api_label: "content API",
    not_found_message: "office server does not support content sync (update it to a later release)",
    conflict_message: None,
};

/// Server-side diagnostics returned by `GET /v1/content/sync/meta`.
///
/// The client uses `recording_count` and `latest_updated_at` to decide
/// whether a full re-pull is warranted (e.g. after a long offline period).
#[derive(Debug, serde::Deserialize)]
#[allow(dead_code)] // fields read by callers that opt into meta-based re-pull heuristics
pub struct ServerMeta {
    pub server_time: String,
    pub recording_count: i64,
    pub latest_updated_at: Option<String>,
}

/// Response to `GET /v1/content/sync` — one page of the delta stream.
///
/// `has_more` is `true` when another page is available; the caller advances
/// the cursor to the last record's `updated_at` and pulls again.
///
/// `purged` carries the server's purge notifications (ledger entries newer
/// than our cursor); the caller tombstones any stale local live copy.
/// `#[serde(default)]` keeps this deserializable against an older server
/// that omits the field (pre-purge binaries) — wire compatibility in both
/// directions.
#[derive(Debug, serde::Deserialize)]
#[allow(dead_code)] // server_time is part of the wire contract; read by diagnostics
pub struct PullResponse {
    pub recordings: Vec<SyncRecording>,
    pub server_time: String,
    pub has_more: bool,
    #[serde(default)]
    pub purged: Vec<PurgedRef>,
}

/// Response to `POST /v1/content/sync` — the fields where the server's local
/// copy won the last-write-wins merge (i.e. the client's push was older).
#[derive(Debug, serde::Deserialize)]
#[allow(dead_code)] // server_time is part of the wire contract
pub struct PushResponse {
    pub conflicts: Vec<MergeConflict>,
    pub server_time: String,
}

/// HTTP client for the office server's `/v1/content/*` API.
///
/// Created via [`ContentRemote::from`] only when the paired connection
/// exposes a Tailscale address (the transport security gate).
///
/// Timeouts are tiered by payload sensitivity to latency:
/// * `meta` — 10s (small diagnostic payload).
/// * `pull` / `push` — 30s (batches up to 200 recordings of field metadata).
/// * audio fetch / upload — 120s (large binary blobs).
/// * SSE subscribe — long-lived; uses the shared redirect-hardened SSE client.
pub struct ContentRemote<'a> {
    api: OfficeApiClient<'a>,
}

impl<'a> ContentRemote<'a> {
    /// Create a `ContentRemote` if content sync can run securely.
    ///
    /// Returns `None` (and the caller falls back to local-only operation)
    /// when **any** of these transport-security gates fails:
    ///
    /// 1. No bearer token (unpaired or keychain miss).
    /// 2. No vocab port (the office server predates the content-sync release
    ///    or did not advertise the port).
    /// 3. **No valid Tailscale address** — the critical gate. Content sync
    ///    must never traverse LAN or public hosts; PHI rides on these
    ///    requests.
    pub fn from(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
    ) -> Option<Self> {
        let api = OfficeApiClient::tailscale_only(conn, bearer, client, CONTENT_PROFILE)?;
        Some(Self { api })
    }

    /// Test-only constructor allowing loopback wiremock fixtures while keeping
    /// [`ContentRemote::from`] strictly Tailscale-only in both test and
    /// production builds.
    #[cfg(test)]
    pub(crate) fn from_test_loopback(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
    ) -> Option<Self> {
        let api =
            OfficeApiClient::tailscale_or_loopback_for_test(conn, bearer, client, CONTENT_PROFILE)?;
        Some(Self { api })
    }

    /// `GET /v1/content/sync/meta` — server diagnostics.
    #[allow(dead_code)] // part of the client API surface; used by re-pull heuristics
    pub async fn meta(&self) -> AppResult<ServerMeta> {
        self.api
            .get_json(
                "/v1/content/sync/meta",
                Duration::from_secs(10),
                "content meta",
            )
            .await
            .map_err(AppError::from)
    }

    /// `GET /v1/content/sync?since={cursor}&limit=200` — incremental delta pull.
    ///
    /// Pass `since = None` for the initial full pull. The response is ordered
    /// by `updated_at` ascending; advance the cursor to the last record's
    /// `updated_at` and pull again while `has_more` is true.
    pub async fn pull(&self, since: Option<&str>) -> AppResult<PullResponse> {
        let path = match since {
            // The cursor is an RFC-3339 timestamp whose `+00:00` suffix
            // decodes as a space under form-url decoding — it MUST be
            // percent-encoded or the server-side `since` filter silently
            // sees a corrupted value.
            Some(cursor) => format!(
                "/v1/content/sync?since={}&limit=200",
                urlencoding::encode(cursor)
            ),
            None => "/v1/content/sync?limit=200".to_string(),
        };
        self.api
            .get_json(&path, Duration::from_secs(30), "content pull")
            .await
            .map_err(AppError::from)
    }

    /// `POST /v1/content/sync` — push local recordings (two-way merge).
    ///
    /// Convenience wrapper over [`Self::push_with_purged`] with no purge refs.
    pub async fn push(&self, recordings: Vec<SyncRecording>) -> AppResult<PushResponse> {
        self.push_with_purged(recordings, Vec::new()).await
    }

    /// `POST /v1/content/sync` — push local recordings and/or purge ledger
    /// notifications (`purged`) to the office server (#6-HIGH-4).
    ///
    /// Wire compatibility: `purged` is omitted when empty so the body stays
    /// byte-identical to `{ "recordings": [...] }` for older servers.
    pub async fn push_with_purged(
        &self,
        recordings: Vec<SyncRecording>,
        purged: Vec<PurgedRef>,
    ) -> AppResult<PushResponse> {
        #[derive(serde::Serialize)]
        struct PushBody {
            recordings: Vec<SyncRecording>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            purged: Vec<PurgedRef>,
        }

        // Log counts only — never the payload (PHI).
        let count = recordings.len();
        let purged_count = purged.len();
        let body = PushBody { recordings, purged };
        let parsed: PushResponse = self
            .api
            .post_json(
                "/v1/content/sync",
                &body,
                Duration::from_secs(30),
                "content push",
            )
            .await?;
        tracing::debug!(
            pushed_count = count,
            purged_count,
            conflict_count = parsed.conflicts.len(),
            "content push ok"
        );
        Ok(parsed)
    }

    /// `GET /v1/content/audio/{id}` — download decrypted audio bytes.
    ///
    /// Returns the raw plaintext audio bytes, or a typed [`RemoteError`]
    /// (notably [`RemoteError::AudioNotFound`] on HTTP 404 so callers classify
    /// missing audio by enum variant rather than prose substring matching).
    /// The caller re-encrypts bytes locally before writing to disk; this
    /// function never persists plaintext.
    pub async fn fetch_audio(&self, recording_id: &str) -> RemoteResult<Vec<u8>> {
        let path = format!("/v1/content/audio/{recording_id}");
        let resp = self
            .api
            .send_request(
                reqwest::Method::GET,
                &path,
                Duration::from_secs(120),
                "content audio fetch",
            )
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            // 404 here means "no audio on the server yet" (row exists, file
            // doesn't) — NOT "server predates content sync".
            return Err(RemoteError::AudioNotFound);
        }
        self.api.check_status(status, Some("content audio fetch"))?;
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| RemoteError::Decode(format!("content audio fetch body: {e}")))?;
        let byte_count = bytes.len();
        tracing::debug!(
            recording_id_len = recording_id.len(),
            byte_count,
            "content audio fetched"
        );
        Ok(bytes.to_vec())
    }

    /// `PUT /v1/content/audio/{id}` — upload plaintext audio bytes
    /// (first-write-wins).
    ///
    /// The body is the raw plaintext audio. The server encrypts it at rest.
    /// A `409 Conflict` response (the file already exists on the server) is
    /// treated as success — the first writer wins and there is nothing more
    /// for us to do.
    pub async fn upload_audio(&self, recording_id: &str, data: Vec<u8>) -> AppResult<()> {
        let path = format!("/v1/content/audio/{recording_id}");
        let byte_count = data.len();
        let resp = self
            .api
            .send_bytes(
                reqwest::Method::PUT,
                &path,
                data,
                "application/octet-stream",
                Duration::from_secs(120),
                "content audio upload",
            )
            .await?;

        let status = resp.status();
        // First-write-wins: a 409 means the server already has this audio;
        // treat as success.
        if status == reqwest::StatusCode::CONFLICT {
            tracing::debug!(
                recording_id_len = recording_id.len(),
                byte_count,
                "content audio upload: server already has file (409 treated as success)"
            );
            return Ok(());
        }
        self.api
            .check_status(status, Some("content audio upload"))?;
        tracing::debug!(
            recording_id_len = recording_id.len(),
            byte_count,
            "content audio upload ok"
        );
        Ok(())
    }

    /// `GET /v1/content/events` — subscribe to SSE change notifications.
    ///
    /// Returns a stream that yields `()` for each `data: changed` event pushed
    /// by the server. Uses the shared redirect-hardened SSE client
    /// (`Policy::none()`, no total timeout) and shared SSE event framing.
    pub async fn subscribe_events(&self) -> AppResult<SseEventStream> {
        self.api
            .subscribe_changed_events("/v1/content/events", "content SSE connect")
            .await
            .map_err(AppError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An older server (pre-purge release) omits `purged` entirely; the
    /// client must deserialize it as an empty vec, not error — wire
    /// compatibility for the new-client → old-server direction.
    #[test]
    fn pull_response_defaults_missing_purged_to_empty() {
        let legacy = serde_json::json!({
            "recordings": [],
            "server_time": "2026-08-17T00:00:00+00:00",
            "has_more": false
        });
        let resp: PullResponse = serde_json::from_value(legacy).expect("legacy payload parses");
        assert!(resp.recordings.is_empty());
        assert!(resp.purged.is_empty());
    }

    /// A newer server includes `purged`; the ids and timestamps round-trip.
    #[test]
    fn pull_response_parses_purged_refs() {
        let payload = serde_json::json!({
            "recordings": [],
            "server_time": "2026-08-17T00:00:00+00:00",
            "has_more": false,
            "purged": [
                { "id": "11111111-1111-1111-1111-111111111111", "purged_at": "2026-08-16T00:00:00+00:00" }
            ]
        });
        let resp: PullResponse = serde_json::from_value(payload).expect("payload parses");
        assert_eq!(
            resp.purged,
            vec![PurgedRef {
                id: "11111111-1111-1111-1111-111111111111".to_string(),
                purged_at: "2026-08-16T00:00:00+00:00".to_string(),
            }]
        );
    }

    #[test]
    fn content_remote_enforces_strict_tailscale_host_policy() {
        let mk = |ts: Option<&str>| PairedConnection {
            lan: Some("192.168.1.10".into()),
            tailscale: ts.map(str::to_string),
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab: Some(11437),
            },
            label: "office".into(),
            tls_fingerprint: None,
        };
        let client = Arc::new(reqwest::Client::new());

        for valid in ["clinic.tail-abc.ts.net", "100.64.0.1", "100.127.255.254"] {
            let conn = mk(Some(valid));
            let remote = ContentRemote::from(&conn, Some("tok".into()), client.clone());
            assert!(remote.is_some(), "valid tailscale host {valid:?} must pass");
        }

        for invalid in [
            "",
            "attacker.example.com",
            "192.168.1.10",
            "127.0.0.1",
            "localhost",
            "attacker.example.com/x.ts.net",
            "attacker.example.com\\x.ts.net",
            "attacker.example.com?x.ts.net",
            "attacker.example.com#x.ts.net",
            "100.64.0.1@attacker.example.com",
            "[100.64.0.1]@attacker.example.com",
            "clinic.tail-abc.ts.net:8080",
        ] {
            let conn = mk(Some(invalid));
            let remote = ContentRemote::from(&conn, Some("tok".into()), client.clone());
            assert!(
                remote.is_none(),
                "non-Tailscale / spoofed host {invalid:?} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn fetch_audio_returns_typed_remote_errors() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();

        Mock::given(method("GET"))
            .and(path("/v1/content/audio/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/content/audio/unauth"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/content/audio/err"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/content/audio/ok"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"RIFFWAVE".to_vec()))
            .mount(&server)
            .await;

        let conn = PairedConnection {
            lan: None,
            tailscale: Some("127.0.0.1".into()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 0,
                whisper: 0,
                pairing: 0,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "office".into(),
            tls_fingerprint: None,
        };
        let remote = ContentRemote::from_test_loopback(
            &conn,
            Some("tok".into()),
            Arc::new(reqwest::Client::new()),
        )
        .expect("remote");

        assert!(matches!(
            remote.fetch_audio("missing").await,
            Err(RemoteError::AudioNotFound)
        ));
        assert!(matches!(
            remote.fetch_audio("unauth").await,
            Err(RemoteError::Unauthorized)
        ));
        assert!(matches!(
            remote.fetch_audio("err").await,
            Err(RemoteError::HttpStatus { status, .. }) if status == reqwest::StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert_eq!(remote.fetch_audio("ok").await.expect("ok"), b"RIFFWAVE");
    }
}
