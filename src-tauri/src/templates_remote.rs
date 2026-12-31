//! HTTP client for the office server's context-templates API.
//!
//! Used by the client side of the sharing feature: when a paired connection
//! is present and the office server advertised a vocab port (which also
//! hosts /v1/context-templates), the context-templates Tauri commands
//! route through here instead of the local SettingsRepo so the server
//! stays the canonical source of truth.

use std::sync::Arc;

use medical_core::error::{AppError, AppResult};
use medical_core::types::settings::ContextTemplate;
use serde::Serialize;

use crate::commands::sharing::PairedConnection;
use crate::office_api_client::{DEFAULT_API_TIMEOUT, OfficeApiClient, ServiceErrorProfile};

const TEMPLATES_PROFILE: ServiceErrorProfile = ServiceErrorProfile {
    api_label: "templates API",
    not_found_message: "Office server does not support context-templates sync (update it to v0.10.34 or later).",
    conflict_message: Some("A template with that name already exists on the office server."),
};

/// HTTP client for the office server's `/v1/context-templates` API.
///
/// Created via [`TemplatesRemote::from`] when a paired connection is present.
/// All methods send bearer-authenticated requests and return `AppResult`.
pub struct TemplatesRemote<'a> {
    api: OfficeApiClient<'a>,
}

impl<'a> TemplatesRemote<'a> {
    /// Create a `TemplatesRemote` if the paired connection supports template
    /// sync (has a vocab port and a bearer token). Returns `None` when the
    /// office server predates the template sync feature or no bearer is
    /// available -- callers fall back to local DB operations.
    pub fn from(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: Arc<reqwest::Client>,
    ) -> Option<Self> {
        let api = OfficeApiClient::lan_or_tailscale(conn, bearer, client, TEMPLATES_PROFILE)?;
        Some(Self { api })
    }

    /// List all context templates from the office server, sorted by name.
    pub async fn list(&self) -> AppResult<Vec<ContextTemplate>> {
        self.api
            .get_json(
                "/v1/context-templates",
                DEFAULT_API_TIMEOUT,
                "templates list",
            )
            .await
            .map_err(AppError::from)
    }

    /// Create or update a context template by name.
    pub async fn upsert(&self, name: &str, body: &str) -> AppResult<ContextTemplate> {
        #[derive(Serialize)]
        struct B<'a> {
            name: &'a str,
            body: &'a str,
        }
        self.api
            .post_json(
                "/v1/context-templates/upsert",
                &B { name, body },
                DEFAULT_API_TIMEOUT,
                "templates upsert",
            )
            .await
            .map_err(AppError::from)
    }

    /// Rename a context template (atomic rename on the server).
    pub async fn rename(&self, old_name: &str, new_name: &str) -> AppResult<ContextTemplate> {
        #[derive(Serialize)]
        struct B<'a> {
            old_name: &'a str,
            new_name: &'a str,
        }
        self.api
            .post_json(
                "/v1/context-templates/rename",
                &B { old_name, new_name },
                DEFAULT_API_TIMEOUT,
                "templates rename",
            )
            .await
            .map_err(AppError::from)
    }

    /// Delete a context template by name.
    pub async fn delete(&self, name: &str) -> AppResult<()> {
        #[derive(Serialize)]
        struct B<'a> {
            name: &'a str,
        }
        self.api
            .post_json_empty(
                "/v1/context-templates/delete",
                &B { name },
                DEFAULT_API_TIMEOUT,
                "templates delete",
            )
            .await
            .map_err(AppError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn templates_remote_falls_back_to_tailscale_when_lan_unreachable() {
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/v1/context-templates"))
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
            TemplatesRemote::from(&conn, Some("tok".into()), Arc::new(reqwest::Client::new()))
                .expect("remote");
        let list = remote
            .list()
            .await
            .expect("must fall back to tailscale when LAN unreachable");
        assert!(list.is_empty());
    }

    /// Regression test: after caching a LAN base URL, a transport error (LAN
    /// disappears) must invalidate the cached URL so the next call fails over
    /// to Tailscale immediately instead of pinning the dead LAN address for
    /// the 45s cache TTL.
    #[tokio::test]
    async fn templates_remote_invalidates_cached_lan_url_on_transport_error_and_fails_over() {
        let (port, lan_listener, ts_listener) =
            crate::office_api_client::tests::bind_dual_loopback_listeners();

        let lan_server = MockServer::builder().listener(lan_listener).start().await;
        Mock::given(method("GET"))
            .and(path("/v1/context-templates"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(vec![ContextTemplate {
                    name: "from-lan".into(),
                    body: "lan".into(),
                }]),
            )
            .mount(&lan_server)
            .await;

        let ts_server = MockServer::builder().listener(ts_listener).start().await;
        Mock::given(method("GET"))
            .and(path("/v1/context-templates"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(vec![ContextTemplate {
                    name: "from-tailscale".into(),
                    body: "ts".into(),
                }]),
            )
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
            TemplatesRemote::from(&conn, Some("tok".into()), Arc::new(reqwest::Client::new()))
                .expect("remote");

        // 1. Initial call hits LAN and caches http://127.0.0.1:{port} for 45s.
        let initial = remote.list().await.expect("initial LAN list");
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].name, "from-lan");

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
        assert_eq!(failover[0].name, "from-tailscale");
    }
}
