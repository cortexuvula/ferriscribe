//! HTTP client for the office server's user-dictionary CRUD + sync API.
//!
//! Mirrors `vocab_remote.rs` and `conditions_remote.rs`: when a paired
//! connection is present and the office server advertised a `vocab_port`,
//! the user-dictionary Tauri commands route through here instead of the
//! local SQLite repo so the server stays the canonical source of truth.
//!
//! In addition to the original list/add/remove CRUD, this client exposes a
//! `sync` (two-way merge, legacy word-only response) method, a
//! [`UserDictRemote::sync_full`] (full-fidelity merge whose response carries
//! tombstones, with a legacy fallback), and a `subscribe_events` (SSE)
//! method that mirror `conditions_remote`.

use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::StreamExt;
use medical_core::error::{AppError, AppResult};
use medical_core::types::RemoteEndpoint;
use medical_core::types::user_dict_entry::{UserDictEntry, deterministic_id};
use serde::Serialize;

use crate::commands::sharing::PairedConnection;

/// Shared `reqwest::Client` for long-lived SSE streams (no total timeout;
/// liveness via server keep-alive + caller reconnect loop). Reused across
/// reconnects instead of allocating a fresh connection pool on every drop.
/// Redirects are explicitly disabled (`Policy::none()`) so a spoofed endpoint
/// cannot redirect bearer-authenticated SSE requests off-network.
static SSE_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .expect("failed to build user-dictionary SSE HTTP client")
});

/// HTTP client for the office server's `/v1/user-dictionary` CRUD API.
///
/// Created via [`UserDictRemote::from`] when a paired connection is present.
/// The dictionary API rides on the same port as the vocab API.
pub struct UserDictRemote<'a> {
    pub conn: &'a PairedConnection,
    pub bearer: String,
    pub client: std::sync::Arc<reqwest::Client>,
}

impl<'a> UserDictRemote<'a> {
    /// Returns `Some(...)` when the paired connection has a `vocab_port`
    /// (the dictionary API rides on the same port as the vocab API) AND a
    /// bearer is available. Otherwise `None` — caller falls back to local DB.
    pub fn from(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: std::sync::Arc<reqwest::Client>,
    ) -> Option<Self> {
        let bearer = bearer?;
        conn.ports.vocab?;
        Some(Self {
            conn,
            bearer,
            client,
        })
    }

    fn endpoint(&self) -> AppResult<RemoteEndpoint> {
        let port = self
            .conn
            .ports
            .vocab
            .ok_or_else(|| AppError::Other("paired server has no dictionary address".into()))?;
        Ok(RemoteEndpoint {
            lan: self.conn.lan.clone(),
            tailscale: self.conn.tailscale.clone(),
            port,
            bearer: None,
        })
    }

    async fn base_url(&self) -> AppResult<String> {
        self.endpoint()?
            .resolve_base_url()
            .await
            .map_err(|e| AppError::Other(format!("paired server unreachable: {:?}", e.reason)))
    }

    fn invalidate_base_url(&self) {
        if let Ok(ep) = self.endpoint() {
            ep.invalidate_cached_url();
        }
    }

    /// List all words in the user dictionary.
    ///
    /// (Legacy CRUD endpoint. The bidirectional-sync path uses [`Self::sync`]
    /// instead, which both pushes local changes and returns the merged list.
    /// Retained for callers that only want a read-only pull without pushing.)
    #[allow(dead_code)]
    pub async fn list(&self) -> AppResult<Vec<String>> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/user-dictionary");
        let resp = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("dict list: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<Vec<String>>()
            .await
            .map_err(|e| AppError::Other(format!("dict list parse: {e}")))
    }

    /// Add a word to the user dictionary. Returns `true` if inserted.
    ///
    /// (Legacy CRUD endpoint. The sync path writes locally then pushes via
    /// [`Self::sync`]. Retained for direct server-side mutation.)
    #[allow(dead_code)]
    pub async fn add(&self, word: &str) -> AppResult<bool> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/user-dictionary");
        let body = AddBody {
            word: word.to_string(),
        };
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("dict add: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<bool>()
            .await
            .map_err(|e| AppError::Other(format!("dict add parse: {e}")))
    }

    /// Push local entries (active + tombstones) and receive the server-merged
    /// active word list back.
    ///
    /// The server applies per-item last-write-wins merge against its own rows
    /// and returns the full resulting active list (as `Vec<String>` of words).
    pub async fn sync(&self, local_entries: Vec<UserDictEntry>) -> AppResult<Vec<String>> {
        let base = self.base_url().await?;
        self.sync_with_base(&base, local_entries).await
    }

    async fn sync_with_base(
        &self,
        base: &str,
        local_entries: Vec<UserDictEntry>,
    ) -> AppResult<Vec<String>> {
        let url = format!("{base}/v1/user-dictionary/sync");
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(&local_entries)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("dict sync: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<Vec<String>>()
            .await
            .map_err(|e| AppError::Other(format!("dict sync parse: {e}")))
    }

    /// Full-fidelity sync (entries incl. tombstones) so deletions propagate.
    ///
    /// Pushes the local full list (active + tombstones) and receives the
    /// server's post-merge FULL entry list, which the caller merges back
    /// into the local store — a deletion on the server (or on another
    /// client) then converges here too, mirroring the condition-chips path.
    ///
    /// Falls back to the legacy word-only [`Self::sync`] when the server
    /// predates the endpoint: a 404 (route unknown) or a 405 (the path
    /// falls through to the DELETE-only `/v1/user-dictionary/{word}` route,
    /// so an older axum server answers POST with Method Not Allowed).
    /// Deletions still propagate TO the server in that mode (the legacy
    /// handler accepts full entries); only the response loses tombstones.
    /// Legacy words are converted to entries with the repo's deterministic
    /// id derivation (see [`legacy_word_to_entry`]) so the local merge has a
    /// uniform shape. Synthesized entries are active with `updated_at`
    /// captured BEFORE the legacy request (see the fallback comment).
    ///
    /// Returns the entry list plus a `legacy` flag (true when the fallback
    /// path ran): legacy responses cannot carry tombstones, so callers
    /// should display the server's active words rather than the local list
    /// (deletions made elsewhere are otherwise invisible in the UI until
    /// the server is upgraded).
    pub async fn sync_full(
        &self,
        local_entries: Vec<UserDictEntry>,
    ) -> AppResult<(Vec<UserDictEntry>, bool)> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/user-dictionary/sync-full");
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(&local_entries)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("dict sync-full: {e}"))
            })?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        {
            // Server predates /sync-full — degrade to the legacy word-only
            // sync and synthesize entries from the returned words.
            //
            // The synthesis timestamp is captured BEFORE the legacy request:
            // a deletion landing on the server while the response is in
            // transit must not be outrun by a fresher synthesized stamp
            // (that would resurrect the word on the next push). Stamping at
            // request time guarantees any such deletion is strictly newer
            // and wins; exact ties are covered by the merge's
            // tombstone-wins tie-break.
            let now = chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
            let words = self.sync_with_base(&base, local_entries).await?;
            return Ok((
                words
                    .iter()
                    // Match `UserDictionaryRepo::add`, which skips empty input.
                    .filter(|w| !w.trim().is_empty())
                    .map(|w| legacy_word_to_entry(w, &now))
                    .collect(),
                true,
            ));
        }
        check_status(&resp).await?;
        let entries = resp
            .json::<Vec<UserDictEntry>>()
            .await
            .map_err(|e| AppError::Other(format!("dict sync-full parse: {e}")))?;
        Ok((entries, false))
    }

    /// Subscribe to SSE change notifications from the office server.
    ///
    /// Returns a stream that yields `()` for each `data: changed` event pushed
    /// by the server's `/v1/user-dictionary/events` endpoint. The stream
    /// stays open until the connection drops or the server closes it; callers
    /// should wrap it in a reconnect loop with backoff.
    ///
    /// **No total timeout is set on the SSE request.** reqwest's `.timeout()`
    /// is a hard total deadline from request start (it does NOT reset on
    /// stream chunks). Capping at 300s — as before — forced a reconnect every
    /// 5 min. Liveness is maintained by the server's keep-alive comments +
    /// the caller's reconnect loop. A shared no-timeout client (`SSE_HTTP_CLIENT`)
    /// is reused across reconnects because the app's shared client carries a
    /// 30s total timeout that would cap the stream.
    ///
    /// The `data: connected` initial event is filtered out (only `changed`
    /// events surface to the caller).
    pub async fn subscribe_events(&self) -> AppResult<impl futures_util::Stream<Item = ()>> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/user-dictionary/events");
        let resp = SSE_HTTP_CLIENT
            .get(&url)
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("dict SSE connect: {e}"))
            })?;
        if !resp.status().is_success() {
            return Err(AppError::Other(format!(
                "dict SSE connect failed: {}",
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

#[derive(Debug, Serialize)]
#[allow(dead_code)]
struct AddBody {
    word: String,
}

async fn check_status(resp: &reqwest::Response) -> AppResult<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(AppError::Other(
            "Office server does not support dictionary sync (update it to v0.10.84 or later)."
                .to_string(),
        ));
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(AppError::Other(
            "Office server rejected the bearer token. Try unpair → re-pair from this client."
                .to_string(),
        ));
    }
    Err(AppError::Other(format!("dictionary API: HTTP {status}")))
}

/// Convert one legacy (word-only) sync response word into a full entry.
///
/// Uses the exact id + normalization derivation `UserDictionaryRepo::add`
/// applies — trim, then [`deterministic_id`] (UUID v5 of the lowercased
/// trimmed word), keeping the trimmed word's case in `word`. A mismatched
/// synthetic id would make the local merge see two distinct entries for
/// one word and duplicate it; the equality is pinned by
/// `legacy_word_to_entry_matches_repo_add` below.
fn legacy_word_to_entry(word: &str, now_iso: &str) -> UserDictEntry {
    let trimmed = word.trim();
    UserDictEntry {
        id: deterministic_id(trimmed),
        word: trimmed.to_string(),
        updated_at: now_iso.to_string(),
        deleted_at: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The legacy-fallback word → entry synthesis must produce the SAME id
    /// and word value that `UserDictionaryRepo::add` wrote for that word —
    /// a mismatched synthetic id would make the local merge treat one word
    /// as two entries and duplicate it. Round-trips several words (mixed
    /// case, padding) through the repo's real write path and compares
    /// against the stored rows.
    #[test]
    fn legacy_word_to_entry_matches_repo_add() {
        let db = medical_db::Database::open_in_memory().expect("db");
        let conn = db.conn().expect("conn");
        let stored_at = "2026-08-17T00:00:00.000Z";

        for raw in ["Lisinopril", "  atenolol  ", "METFORMIN", "hctz"] {
            // The real write path (trims + derives the id internally).
            medical_db::user_dictionary::UserDictionaryRepo::add(&conn, raw, stored_at)
                .expect("add via repo");

            // What the legacy server echoes back: the stored (trimmed) word.
            let stored = medical_db::user_dictionary::UserDictionaryRepo::list_all(&conn)
                .expect("list_all")
                .into_iter()
                .find(|e| e.word == raw.trim())
                .expect("stored entry");

            // Synthesis at a LATER timestamp — only id and word must match;
            // updated_at is deliberately "now" for the merge clock.
            let synthesized = legacy_word_to_entry(&stored.word, "2026-08-17T12:00:00.000Z");
            assert_eq!(
                synthesized.id, stored.id,
                "synthesized id must equal the repo-derived id"
            );
            assert_eq!(
                synthesized.word, stored.word,
                "synthesized word must equal the repo-stored word"
            );
            assert!(
                synthesized.deleted_at.is_none(),
                "legacy words are active by construction"
            );
        }
    }

    #[tokio::test]
    async fn sse_changed_stream_buffers_split_chunks_and_crlf() {
        let chunks: Vec<Result<&[u8], ()>> = vec![
            Ok(b"data: connected\r\n\r\n"),
            Ok(b"dat"),
            Ok(b"a: changed\r"),
            Ok(b"\n\r\n"),
            Ok(b"data: changed\n\ndata: changed\n\n"),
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
    async fn user_dict_remote_falls_back_to_tailscale_when_lan_unreachable() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/v1/user-dictionary"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!(["metformin"])),
            )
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
        let remote = UserDictRemote::from(
            &conn,
            Some("tok".into()),
            std::sync::Arc::new(reqwest::Client::new()),
        )
        .expect("remote");
        let list = remote
            .list()
            .await
            .expect("must fall back to tailscale when LAN unreachable");
        assert_eq!(list, vec!["metformin"]);
    }

    #[tokio::test]
    async fn user_dict_remote_sse_and_sync_refuse_307_and_308_redirects() {
        use wiremock::matchers::{any, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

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
                .and(path("/v1/user-dictionary/events"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", format!("{}/events", redirect_target.uri())),
                )
                .expect(1)
                .mount(&origin)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/user-dictionary/sync-full"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("location", format!("{}/sync-full", redirect_target.uri())),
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
            let remote = UserDictRemote::from(
                &conn,
                Some("synthetic-bearer-fixture".into()),
                shared_client.clone(),
            )
            .expect("remote");

            let sse_err = match remote.subscribe_events().await {
                Ok(_) => panic!("dict SSE {status} redirect must fail, not follow"),
                Err(e) => e,
            };
            assert!(
                sse_err.to_string().contains(&status.to_string()),
                "expected {status} error on dict SSE, got: {sse_err}"
            );

            let sync_err = remote
                .sync_full(vec![])
                .await
                .expect_err("dict sync_full 307/308 redirect must fail, not follow");
            assert!(
                sync_err.to_string().contains(&status.to_string()),
                "expected {status} error on dict sync_full, got: {sync_err}"
            );

            origin.verify().await;
            redirect_target.verify().await;
        }
    }
}
