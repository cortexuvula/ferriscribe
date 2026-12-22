//! HTTP client for the office server's condition-chips API.
//!
//! Used by the client side of the sharing feature: when a paired connection
//! is present and the office server advertised a vocab port (which also
//! hosts /v1/condition-chips), the condition-chip Tauri commands route
//! through here instead of the local repo so the server stays the
//! canonical source of truth.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::StreamExt;
use medical_core::error::{AppError, AppResult};
use medical_core::types::RemoteEndpoint;
use medical_core::types::condition_chip::ConditionChip;

use crate::commands::sharing::PairedConnection;

/// Build a dedicated `reqwest::Client` for a long-lived SSE stream (no total
/// timeout; liveness via server keep-alive + caller reconnect loop). Redirects
/// are disabled (`Policy::none()`) so a spoofed endpoint cannot redirect the
/// bearer-authenticated SSE request off-network. See
/// [`ConditionsRemote::subscribe_events`] for the rationale.
fn sse_client() -> AppResult<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Other(format!("SSE client build: {e}")))
}

/// HTTP client for the office server's `/v1/condition-chips` API.
///
/// Created via [`ConditionsRemote::from`] when a paired connection is present.
/// All methods send bearer-authenticated requests and return `AppResult`.
pub struct ConditionsRemote<'a> {
    pub conn: &'a PairedConnection,
    pub bearer: String,
    pub client: std::sync::Arc<reqwest::Client>,
}

impl<'a> ConditionsRemote<'a> {
    /// Create a `ConditionsRemote` if the paired connection supports chip
    /// sync (has a vocab port and a bearer token). Returns `None` when the
    /// office server predates the chip sync feature or no bearer is
    /// available -- callers fall back to local DB operations.
    pub fn from(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: std::sync::Arc<reqwest::Client>,
    ) -> Option<Self> {
        let bearer = bearer?;
        // Condition chips ride on the same port as the vocab API. Absence
        // means the office server predates the chip-sync release; treat
        // that as "chip sync unavailable" and fall back to local.
        conn.ports.vocab?;
        Some(Self {
            conn,
            bearer,
            client,
        })
    }

    async fn base_url(&self) -> AppResult<String> {
        let port = self
            .conn
            .ports
            .vocab
            .ok_or_else(|| AppError::Other("paired server has no vocab address".into()))?;
        let ep = RemoteEndpoint {
            lan: self.conn.lan.clone(),
            tailscale: self.conn.tailscale.clone(),
            port,
            bearer: None,
        };
        ep.resolve_base_url()
            .await
            .map_err(|e| AppError::Other(format!("paired server unreachable: {:?}", e.reason)))
    }

    /// List all active condition chips from the office server.
    pub async fn list(&self) -> AppResult<Vec<ConditionChip>> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/condition-chips");
        let resp = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| AppError::Other(format!("conditions list: {e}")))?;
        check_status(&resp).await?;
        resp.json::<Vec<ConditionChip>>()
            .await
            .map_err(|e| AppError::Other(format!("conditions list parse: {e}")))
    }

    /// Push local chips and receive the server-merged list back.
    ///
    /// The server applies per-item last-write-wins merge against its own
    /// rows and returns the full resulting list.
    pub async fn sync(&self, local_chips: Vec<ConditionChip>) -> AppResult<Vec<ConditionChip>> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/condition-chips/sync");
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(&local_chips)
            .send()
            .await
            .map_err(|e| AppError::Other(format!("conditions sync: {e}")))?;
        check_status(&resp).await?;
        resp.json::<Vec<ConditionChip>>()
            .await
            .map_err(|e| AppError::Other(format!("conditions sync parse: {e}")))
    }

    /// Subscribe to SSE change notifications from the office server.
    ///
    /// Returns a stream that yields `()` for each `data: changed` event pushed
    /// by the server's `/v1/condition-chips/events` endpoint. The stream stays
    /// open until the connection drops or the server closes it; callers should
    /// wrap it in a reconnect loop with backoff.
    ///
    /// **No total timeout is set on the SSE request.** reqwest's `.timeout()`
    /// is a hard total deadline from request start (it does NOT reset on
    /// stream chunks). Capping at 300s — as before — forced a reconnect every
    /// 5 min. Liveness is maintained by the server's keep-alive comments +
    /// the caller's reconnect loop. A dedicated client is built here because
    /// the shared client carries a 30s total timeout that would cap the
    /// stream.
    ///
    /// The `data: connected` initial event is filtered out (only `changed`
    /// events surface to the caller).
    pub async fn subscribe_events(&self) -> AppResult<impl futures_util::Stream<Item = ()>> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/condition-chips/events");
        let resp = sse_client()?
            .get(&url)
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| AppError::Other(format!("SSE connect: {e}")))?;
        if !resp.status().is_success() {
            return Err(AppError::Other(format!(
                "SSE connect failed: {}",
                resp.status()
            )));
        }
        Ok(sse_changed_stream(Box::pin(resp.bytes_stream())))
    }
}

/// Buffer raw SSE byte chunks, normalize `\r\n` to `\n`, and split on `\n\n`
/// so TCP reads that bisect `data: changed` never drop notifications.
fn sse_changed_stream<S, B, E>(bytes_stream: S) -> impl futures_util::Stream<Item = ()>
where
    S: futures_util::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    futures_util::stream::unfold(
        (bytes_stream, String::new(), VecDeque::<()>::new()),
        |(mut stream, mut buf, mut pending)| async move {
            loop {
                if let Some(()) = pending.pop_front() {
                    return Some(((), (stream, buf, pending)));
                }
                match stream.next().await {
                    Some(Ok(bytes)) => {
                        buf.push_str(&String::from_utf8_lossy(bytes.as_ref()));
                        if buf.contains("\r\n") {
                            buf = buf.replace("\r\n", "\n");
                        }
                        while let Some(pos) = buf.find("\n\n") {
                            let event: String = buf.drain(..pos + 2).collect();
                            for line in event.lines() {
                                if line.starts_with("data: changed") {
                                    pending.push_back(());
                                    break;
                                }
                            }
                        }
                        if buf.len() > 64 * 1024 {
                            buf.clear();
                        }
                    }
                    Some(Err(_)) | None => return None,
                }
            }
        },
    )
}

async fn check_status(resp: &reqwest::Response) -> AppResult<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(AppError::Other(
            "Office server does not support condition-chip sync (update it to a later release)."
                .to_string(),
        ));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(AppError::Other(
            "Office server rejected the bearer token. Try unpair → re-pair from this client."
                .to_string(),
        ));
    }
    if status == reqwest::StatusCode::CONFLICT {
        return Err(AppError::Other(
            "A condition chip conflict occurred on the office server.".to_string(),
        ));
    }
    Err(AppError::Other(format!("conditions API: HTTP {status}")))
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let events: Vec<()> = sse_changed_stream(futures_util::stream::iter(chunks))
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
        };
        let remote = ConditionsRemote::from(
            &conn,
            Some("tok".into()),
            std::sync::Arc::new(reqwest::Client::new()),
        )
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
}
