//! HTTP client for the office server's vocab CRUD API.
//!
//! Used by the client side of the sharing feature: when a paired connection
//! is present and the office server advertised a `vocab_port`, vocabulary
//! Tauri commands route through here instead of the local SQLite repo so
//! the server stays the canonical source of truth.

use medical_core::error::{AppError, AppResult};
use medical_core::types::RemoteEndpoint;
use medical_core::types::vocabulary::VocabularyEntry;
use serde::Serialize;
use uuid::Uuid;

use crate::commands::sharing::PairedConnection;

/// HTTP client for the office server's `/v1/vocabulary` CRUD API.
///
/// Created via [`VocabRemote::from`] when a paired connection is present.
/// All methods send bearer-authenticated requests and return `AppResult`.
pub struct VocabRemote<'a> {
    pub conn: &'a PairedConnection,
    pub bearer: String,
    pub client: std::sync::Arc<reqwest::Client>,
}

impl<'a> VocabRemote<'a> {
    /// Create a `VocabRemote` if the paired connection has a vocab port AND a
    /// reachable address (LAN preferred, Tailscale fallback) and a bearer is
    /// available. Returns `None` when the office server predates the vocab-sync
    /// feature -- callers fall back to local DB operations.
    pub fn from(
        conn: &'a PairedConnection,
        bearer: Option<String>,
        client: std::sync::Arc<reqwest::Client>,
    ) -> Option<Self> {
        let bearer = bearer?;
        // No vocab_port → office server is older than the vocab-sync feature.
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
            .ok_or_else(|| AppError::Other("paired server has no vocab address".into()))?;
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

    /// List vocabulary entries from the office server, optionally filtered by
    /// category.
    pub async fn list(&self, category: Option<&str>) -> AppResult<Vec<VocabularyEntry>> {
        self.list_filtered(category, false).await
    }

    /// List only enabled vocabulary entries from the office server using
    /// `?enabled=1` so disabled entries are not serialized over the LAN.
    /// Defensively filters client-side too so older office servers that ignore
    /// the query parameter still return enabled entries only.
    pub async fn list_enabled(&self) -> AppResult<Vec<VocabularyEntry>> {
        Ok(self
            .list_filtered(None, true)
            .await?
            .into_iter()
            .filter(|e| e.enabled)
            .collect())
    }

    async fn list_filtered(
        &self,
        category: Option<&str>,
        enabled_only: bool,
    ) -> AppResult<Vec<VocabularyEntry>> {
        let base = self.base_url().await?;
        let mut url = format!("{base}/v1/vocabulary");
        let mut has_query = false;
        if let Some(c) = category {
            url.push_str(&format!("?category={}", urlencoding::encode(c)));
            has_query = true;
        }
        if enabled_only {
            url.push(if has_query { '&' } else { '?' });
            url.push_str("enabled=1");
        }
        let resp = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab list: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<Vec<VocabularyEntry>>()
            .await
            .map_err(|e| AppError::Other(format!("vocab list parse: {e}")))
    }

    /// Get vocabulary counts as `(total, enabled)`.
    pub async fn count(&self) -> AppResult<(u32, u32)> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/vocabulary/count");
        let resp = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab count: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<(u32, u32)>()
            .await
            .map_err(|e| AppError::Other(format!("vocab count parse: {e}")))
    }

    /// Insert a new vocabulary entry on the office server.
    pub async fn insert(&self, body: &UpsertBody) -> AppResult<VocabularyEntry> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/vocabulary");
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab insert: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<VocabularyEntry>()
            .await
            .map_err(|e| AppError::Other(format!("vocab insert parse: {e}")))
    }

    /// Insert or update a vocabulary entry by `find_text` on the office server.
    ///
    /// Uses `POST /v1/vocabulary/upsert` on current office servers. If an older
    /// server returns `404 Not Found` (route absent), degrades gracefully to
    /// `POST /v1/vocabulary` and, on `409 Conflict`, looks up the matching
    /// existing entry and updates it via `PUT /v1/vocabulary/{id}` so paired
    /// imports never abort mid-batch on duplicates.
    pub async fn upsert(&self, body: &UpsertBody) -> AppResult<VocabularyEntry> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/vocabulary/upsert");
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab upsert: {e}"))
            })?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return self.upsert_fallback_insert_or_update(&base, body).await;
        }
        check_status(&resp).await?;
        resp.json::<VocabularyEntry>()
            .await
            .map_err(|e| AppError::Other(format!("vocab upsert parse: {e}")))
    }

    async fn upsert_fallback_insert_or_update(
        &self,
        base: &str,
        body: &UpsertBody,
    ) -> AppResult<VocabularyEntry> {
        let url = format!("{base}/v1/vocabulary");
        let resp = self
            .client
            .post(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab insert: {e}"))
            })?;
        if resp.status() == reqwest::StatusCode::CONFLICT {
            let existing = self
                .list(None)
                .await?
                .into_iter()
                .find(|e| e.find_text == body.find_text)
                .ok_or_else(|| {
                    AppError::Other(
                        "A vocabulary entry with that find text already exists on the office server."
                            .to_string(),
                    )
                })?;
            return self.update(existing.id, body).await;
        }
        check_status(&resp).await?;
        resp.json::<VocabularyEntry>()
            .await
            .map_err(|e| AppError::Other(format!("vocab insert parse: {e}")))
    }

    /// Replace an existing vocabulary entry by UUID.
    pub async fn update(&self, id: Uuid, body: &UpsertBody) -> AppResult<VocabularyEntry> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/vocabulary/{id}");
        let resp = self
            .client
            .put(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab update: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<VocabularyEntry>()
            .await
            .map_err(|e| AppError::Other(format!("vocab update parse: {e}")))
    }

    /// Delete a single vocabulary entry by UUID.
    pub async fn delete(&self, id: Uuid) -> AppResult<()> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/vocabulary/{id}");
        let resp = self
            .client
            .delete(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab delete: {e}"))
            })?;
        check_status(&resp).await?;
        Ok(())
    }

    /// Delete all vocabulary entries on the office server.
    pub async fn delete_all(&self) -> AppResult<u32> {
        let base = self.base_url().await?;
        let url = format!("{base}/v1/vocabulary");
        let resp = self
            .client
            .delete(&url)
            .timeout(std::time::Duration::from_secs(15))
            .bearer_auth(&self.bearer)
            .send()
            .await
            .map_err(|e| {
                self.invalidate_base_url();
                AppError::Other(format!("vocab delete_all: {e}"))
            })?;
        check_status(&resp).await?;
        resp.json::<u32>()
            .await
            .map_err(|e| AppError::Other(format!("vocab delete_all parse: {e}")))
    }
}

#[derive(Debug, Serialize)]
pub struct UpsertBody {
    pub find_text: String,
    pub replacement: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_sensitive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

async fn check_status(resp: &reqwest::Response) -> AppResult<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(AppError::Other(
            "Office server does not support vocabulary sync (update it to v0.10.31 or later)."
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
        // The server maps unique-index violations (duplicate find_text on
        // insert/update) to 409.
        return Err(AppError::Other(
            "A vocabulary entry with that find text already exists on the office server."
                .to_string(),
        ));
    }
    Err(AppError::Other(format!("vocab API: HTTP {status}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use medical_core::types::vocabulary::VocabularyCategory;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn vocab_remote_falls_back_to_tailscale_when_lan_unreachable_and_upserts_duplicates() {
        let server = MockServer::start().await;
        let port = server.address().port();

        let existing_id = Uuid::new_v4();
        let now = Utc::now();
        let updated_entry = VocabularyEntry {
            id: existing_id,
            find_text: "htn".into(),
            replacement: "essential hypertension".into(),
            category: VocabularyCategory::General,
            case_sensitive: false,
            priority: 1,
            enabled: true,
            created_at: now,
            updated_at: now,
        };

        // Simulate an older server that returns 404 on /v1/vocabulary/upsert,
        // 409 on POST /v1/vocabulary, lists existing entry, and accepts PUT.
        Mock::given(method("POST"))
            .and(path("/v1/vocabulary/upsert"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/vocabulary"))
            .respond_with(ResponseTemplate::new(409))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/vocabulary"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![&updated_entry]))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("/v1/vocabulary/{existing_id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(&updated_entry))
            .mount(&server)
            .await;

        // Unreachable LAN host + reachable Tailscale (loopback mock) host.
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
        let remote = VocabRemote::from(
            &conn,
            Some("tok".into()),
            std::sync::Arc::new(reqwest::Client::new()),
        )
        .expect("remote");
        let body = UpsertBody {
            find_text: "htn".into(),
            replacement: "essential hypertension".into(),
            category: Some("general".into()),
            case_sensitive: Some(false),
            priority: Some(1),
            enabled: Some(true),
        };
        let result = remote
            .upsert(&body)
            .await
            .expect("must fall back to tailscale and update duplicate on 409");
        assert_eq!(result.id, existing_id);
        assert_eq!(result.replacement, "essential hypertension");
    }

    #[tokio::test]
    async fn list_enabled_sends_enabled_query_and_filters_legacy_responses() {
        use wiremock::matchers::query_param;

        let server = MockServer::start().await;
        let port = server.address().port();
        let now = Utc::now();
        let enabled_entry = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "htn".into(),
            replacement: "hypertension".into(),
            category: VocabularyCategory::General,
            case_sensitive: false,
            priority: 0,
            enabled: true,
            created_at: now,
            updated_at: now,
        };
        let disabled_entry = VocabularyEntry {
            id: Uuid::new_v4(),
            find_text: "sob".into(),
            replacement: "shortness of breath".into(),
            category: VocabularyCategory::General,
            case_sensitive: false,
            priority: 0,
            enabled: false,
            created_at: now,
            updated_at: now,
        };

        // Simulate an older server that receives ?enabled=1 but ignores it and
        // returns both enabled and disabled rows; client must filter defensively.
        Mock::given(method("GET"))
            .and(path("/v1/vocabulary"))
            .and(query_param("enabled", "1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(vec![&enabled_entry, &disabled_entry]),
            )
            .mount(&server)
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
        let remote = VocabRemote::from(
            &conn,
            Some("tok".into()),
            std::sync::Arc::new(reqwest::Client::new()),
        )
        .expect("remote");

        let list = remote.list_enabled().await.expect("list_enabled");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].find_text, "htn");
    }
}
