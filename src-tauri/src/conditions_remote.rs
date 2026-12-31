//! HTTP client for the office server's condition-chips API.
//!
//! Used by the client side of the sharing feature: when a paired connection
//! is present and the office server advertised a vocab port (which also
//! hosts /v1/condition-chips), the condition-chip Tauri commands route
//! through here instead of the local repo so the server stays the
//! canonical source of truth.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::condition_chip::ConditionChip;

use crate::commands::sharing::PairedConnection;
use crate::office_api_client::{
    DEFAULT_API_TIMEOUT, OfficeApiClient, ServiceErrorProfile, SseEventStream,
};

const CONDITIONS_PROFILE: ServiceErrorProfile = ServiceErrorProfile {
    api_label: "conditions API",
    not_found_message: "Office server does not support condition-chip sync (update it to a later release).",
    conflict_message: Some("A condition chip conflict occurred on the office server."),
};

/// HTTP client for the office server's `/v1/condition-chips` API.
///
/// Created via [`ConditionsRemote::from`] when a paired connection is present.
/// All methods send bearer-authenticated requests and return `AppResult`.
pub struct ConditionsRemote<'a> {
    api: OfficeApiClient<'a>,
}

impl<'a> ConditionsRemote<'a> {
    /// Create a `ConditionsRemote` if the paired connection supports chip
    /// sync (has a vocab port and a bearer token). Returns `None` when the
    /// office server predates the chip sync feature or no bearer is
    /// available -- callers fall back to local DB operations.
    pub fn from(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
    ) -> Option<Self> {
        let api = OfficeApiClient::lan_or_tailscale(conn, bearer, client, CONDITIONS_PROFILE)?;
        Some(Self { api })
    }

    /// List all active condition chips from the office server.
    pub async fn list(&self) -> AppResult<Vec<ConditionChip>> {
        self.api
            .get_json(
                "/v1/condition-chips",
                DEFAULT_API_TIMEOUT,
                "conditions list",
            )
            .await
            .map_err(AppError::from)
    }

    /// Push local chips and receive the server-merged list back.
    ///
    /// The server applies per-item last-write-wins merge against its own
    /// rows and returns the full resulting list.
    pub async fn sync(&self, local_chips: Vec<ConditionChip>) -> AppResult<Vec<ConditionChip>> {
        self.api
            .post_json(
                "/v1/condition-chips/sync",
                &local_chips,
                DEFAULT_API_TIMEOUT,
                "conditions sync",
            )
            .await
            .map_err(AppError::from)
    }

    /// Subscribe to SSE change notifications from the office server.
    ///
    /// Returns a stream that yields `()` for each `data: changed` event pushed
    /// by the server's `/v1/condition-chips/events` endpoint. Uses the shared
    /// redirect-hardened SSE client (`Policy::none()`, no total timeout).
    pub async fn subscribe_events(&self) -> AppResult<SseEventStream> {
        self.api
            .subscribe_changed_events("/v1/condition-chips/events", "SSE connect")
            .await
            .map_err(AppError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn sse_changed_stream_buffers_split_chunks_and_crlf() {
        let chunks: Vec<Result<&[u8], ()>> = vec![
            Ok(b"data: connected\r\n\r\n"),
            Ok(b"da"),
            Ok(b"ta: chan"),
            Ok(b"ged\r\n\r\n"),
            Ok(b": keep-alive\n\ndata: changed\n\ndata: changed\n\n"),
        ];
        let events: Vec<()> =
            crate::office_api_client::sse_changed_stream(futures_util::stream::iter(chunks))
                .collect()
                .await;
        assert_eq!(
            events.len(),
            3,
            "split and coalesced changed events must all arrive"
        );
    }

    #[tokio::test]
    async fn conditions_remote_falls_back_to_tailscale_when_lan_unreachable() {
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/v1/condition-chips"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;

        let conn = PairedConnection {
            lan: Some("240.0.0.1".into()),
            tailscale: Some("127.0.0.1".into()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "office".into(),
            tls_fingerprint: None,
        };
        let remote =
            ConditionsRemote::from(&conn, Some("tok".into()), Arc::new(reqwest::Client::new()))
                .expect("remote");
        let list = remote
            .list()
            .await
            .expect("must fall back to tailscale when LAN unreachable");
        assert!(list.is_empty());
    }

    #[tokio::test]
    async fn conditions_remote_sse_and_sync_refuse_307_and_308_redirects() {
        use wiremock::matchers::any;

        let shared_client =
            std::sync::Arc::new(crate::state::build_shared_http_client().expect("shared client"));

        for status in [307u16, 308u16] {
            let redirect_target = MockServer::start().await;
            Mock::given(any())
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .expect(0)
                .mount(&redirect_target)
                .await;

            let origin = MockServer::start().await;
            let port = origin.address().port();
            Mock::given(method("GET"))
                .and(path("/v1/condition-chips/events"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", format!("{}/events", redirect_target.uri())),
                )
                .expect(1)
                .mount(&origin)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/condition-chips/sync"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", format!("{}/sync", redirect_target.uri())),
                )
                .expect(1)
                .mount(&origin)
                .await;

            let conn = PairedConnection {
                lan: Some("127.0.0.1".into()),
                tailscale: None,
                ports: medical_sharing::qr::PairPorts {
                    ollama: 11435,
                    whisper: 8081,
                    pairing: 11436,
                    lmstudio: None,
                    omlx: None,
                    vocab: Some(port),
                },
                label: "office".into(),
                tls_fingerprint: None,
            };
            let remote = ConditionsRemote::from(
                &conn,
                Some("synthetic-bearer-fixture".into()),
                shared_client.clone(),
            )
            .expect("remote");

            let sse_err = match remote.subscribe_events().await {
                Ok(_) => panic!("SSE {status} redirect must fail, not follow"),
                Err(e) => e,
            };
            assert!(
                sse_err.to_string().contains(&status.to_string()),
                "expected {status} error on SSE, got: {sse_err}"
            );

            let sync_err = remote
                .sync(vec![])
                .await
                .expect_err("sync 307/308 redirect must fail, not follow");
            assert!(
                sync_err.to_string().contains(&status.to_string()),
                "expected {status} error on sync, got: {sync_err}"
            );

            origin.verify().await;
            redirect_target.verify().await;
        }
    }

    /// Regression test: after caching a LAN base URL, a transport error (LAN
    /// disappears) must invalidate the cached URL so the next call fails over
    /// to Tailscale immediately instead of pinning the dead LAN address for
    /// the 45s cache TTL.
    #[tokio::test]
    async fn conditions_remote_invalidates_cached_lan_url_on_transport_error_and_fails_over() {
        let (port, lan_listener, ts_listener) =
            crate::office_api_client::tests::bind_dual_loopback_listeners();

        let lan_chip = ConditionChip {
            id: "11111111-1111-1111-1111-111111111111".into(),
            text: "from-lan".into(),
            sort_order: 0,
            updated_at: "2026-08-17T00:00:00.000Z".into(),
            deleted_at: None,
            use_count: 1,
        };
        let ts_chip = ConditionChip {
            id: "22222222-2222-2222-2222-222222222222".into(),
            text: "from-tailscale".into(),
            sort_order: 0,
            updated_at: "2026-08-17T00:00:00.000Z".into(),
            deleted_at: None,
            use_count: 1,
        };

        let lan_server = MockServer::builder().listener(lan_listener).start().await;
        Mock::given(method("GET"))
            .and(path("/v1/condition-chips"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![&lan_chip]))
            .mount(&lan_server)
            .await;

        let ts_server = MockServer::builder().listener(ts_listener).start().await;
        Mock::given(method("GET"))
            .and(path("/v1/condition-chips"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![&ts_chip]))
            .mount(&ts_server)
            .await;

        let conn = PairedConnection {
            lan: Some("127.0.0.1".into()),
            tailscale: Some("::1".into()),
            ports: medical_sharing::qr::PairPorts {
                ollama: 11435,
                whisper: 8081,
                pairing: 11436,
                lmstudio: None,
                omlx: None,
                vocab: Some(port),
            },
            label: "office".into(),
            tls_fingerprint: None,
        };
        let remote =
            ConditionsRemote::from(&conn, Some("tok".into()), Arc::new(reqwest::Client::new()))
                .expect("remote");

        // 1. Initial call hits LAN and caches http://127.0.0.1:{port} for 45s.
        let initial = remote.list().await.expect("initial LAN list");
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].text, "from-lan");

        // 2. Drop the LAN server so the cached LAN URL becomes unreachable.
        drop(lan_server);
        crate::office_api_client::tests::wait_until_v4_closed(port).await;

        // 3. First call after drop hits the cached dead LAN URL, fails with a
        //    transport error, and MUST invalidate the cached base URL.
        assert!(
            remote.list().await.is_err(),
            "call against dropped cached LAN URL must fail"
        );

        // 4. Next call re-probes (LAN dead -> Tailscale ::1 alive) and succeeds
        //    immediately without waiting for the 45s cache TTL.
        let failover = remote
            .list()
            .await
            .expect("must fail over to Tailscale after cache invalidation");
        assert_eq!(failover.len(), 1);
        assert_eq!(failover[0].text, "from-tailscale");
    }
}
