//! HTTP client for Whisper STT API communication.

use std::sync::Arc;
use std::time::Duration;

use rand::Rng;
use reqwest::{
    Client, StatusCode,
    multipart::{Form, Part},
};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use medical_core::error::{AppError, AppResult, ServiceKind};
use medical_core::types::settings::{AppConfig, LocalSttEngine};

/// Default total wall-clock budget for retrying busy (`429` / `503`) remote STT responses.
pub const DEFAULT_STT_BUSY_MAX_WAIT: Duration = Duration::from_secs(90);
/// Default initial backoff before retrying a busy remote STT response.
pub const DEFAULT_STT_BUSY_INITIAL_DELAY: Duration = Duration::from_secs(2);
/// Default per-attempt delay cap for busy remote STT retries (without `Retry-After`).
pub const DEFAULT_STT_BUSY_MAX_DELAY: Duration = Duration::from_secs(10);
/// Default cap applied to server-supplied `Retry-After` headers on remote STT retries.
pub const DEFAULT_STT_RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

/// Busy-retry policy for remote STT uploads (`429` / `503`).
#[derive(Debug, Clone)]
pub struct SttRetryConfig {
    /// Total wall-clock budget for busy (`429` / `503`) retries. `Duration::ZERO`
    /// disables retries completely.
    pub busy_max_wait: Duration,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub retry_after_cap: Duration,
}

impl Default for SttRetryConfig {
    fn default() -> Self {
        Self {
            busy_max_wait: DEFAULT_STT_BUSY_MAX_WAIT,
            initial_delay: DEFAULT_STT_BUSY_INITIAL_DELAY,
            max_delay: DEFAULT_STT_BUSY_MAX_DELAY,
            retry_after_cap: DEFAULT_STT_RETRY_AFTER_CAP,
        }
    }
}

impl SttRetryConfig {
    /// Disable all remote STT busy retries (sends exactly once).
    pub fn disabled() -> Self {
        Self {
            busy_max_wait: Duration::ZERO,
            ..Self::default()
        }
    }

    /// Construct from persisted user settings (`auto_retry_failed=false` or
    /// `max_retry_attempts=0` disables remote STT busy retries).
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        if !cfg.auto_retry_failed || cfg.max_retry_attempts == 0 {
            return Self::disabled();
        }
        Self::default()
    }

    fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let millis = self.initial_delay.as_millis() as f64 * 2.0_f64.powi(attempt as i32);
        let capped = millis.min(self.max_delay.as_millis() as f64) as u64;
        let base = Duration::from_millis(capped);
        if base.is_zero() {
            return base;
        }
        let factor = rand::rng().random_range(0.75..=1.25);
        Duration::from_millis((base.as_millis() as f64 * factor) as u64)
    }
}

/// PHI-safe wait/retry notification emitted while remote STT is waiting on a
/// busy (`429` / `503`) transcription server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttWaitEvent {
    BusyRetry {
        attempt: u32,
        delay_secs: u64,
        status_code: u16,
    },
}

/// Callback receiving PHI-safe [`SttWaitEvent`] notifications for the current task.
pub type SttWaitObserver = Arc<dyn Fn(SttWaitEvent) + Send + Sync>;

tokio::task_local! {
    static STT_WAIT_OBSERVER: SttWaitObserver;
}

/// Run `fut` with a task-local [`SttWaitObserver`] that receives [`SttWaitEvent`]s
/// whenever [`post_audio_with_retry`] backs off on a busy (`429` / `503`) response.
pub async fn with_stt_wait_observer<F, T>(observer: SttWaitObserver, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    STT_WAIT_OBSERVER.scope(observer, fut).await
}

fn notify_stt_wait(event: SttWaitEvent) {
    let _ = STT_WAIT_OBSERVER.try_with(|obs| obs(event));
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = headers.get(reqwest::header::RETRY_AFTER)?;
    let s = v.to_str().ok()?;
    s.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Response structure from Whisper API `verbose_json` format.
///
/// Contains timestamped segments, optional detected language, and optional
/// full-text transcript. Server implementations may omit `language` or `text`.
#[derive(Debug, Deserialize)]
pub struct VerboseJson {
    #[serde(default)]
    pub segments: Vec<VerboseSegment>,
    #[serde(default)]
    pub words: Vec<VerboseWord>,
    #[serde(skip)]
    pub engine: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

/// Word timestamps returned by Cohere and compatible servers.
#[derive(Debug, Deserialize)]
pub struct VerboseWord {
    pub start: f64,
    pub end: f64,
    pub word: String,
}

/// Individual segment from Whisper API response.
///
/// Timestamps are in seconds (f32 from the server, used as-is by the merge layer).
#[derive(Debug, Deserialize)]
pub struct VerboseSegment {
    /// Segment start time in seconds.
    pub start: f32,
    /// Segment end time in seconds.
    pub end: f32,
    /// Transcribed text for this segment. May be `None` for silent segments.
    #[serde(default)]
    pub text: Option<String>,
}

/// Optional per-request decode overrides forwarded to the remote Whisper
/// multipart endpoint so hallucination retries (`best_of > 1`, `no_context = false`)
/// vary remote decode parameters instead of replaying an identical request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteDecodeOptions {
    pub best_of: Option<u32>,
    pub no_context: Option<bool>,
}

/// Post audio to Whisper API and return parsed transcription.
///
/// Handles multipart form upload, authentication, error responses, and cancellation.
///
/// `engine` is the engine to ask an office server for (closed enum
/// `x-ferriscribe-stt-engine` request header). `None` sends no header, so an
/// older server routes to its active engine. Whichever engine the server
/// REPORTS back is what lands in [`VerboseJson::engine`].
#[allow(clippy::too_many_arguments)]
pub async fn post_audio(
    client: &Client,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    engine: Option<LocalSttEngine>,
    wav_bytes: Vec<u8>,
    language: Option<&str>,
    decode: RemoteDecodeOptions,
    cancel: &CancellationToken,
) -> AppResult<VerboseJson> {
    post_audio_with_retry(
        client,
        base_url,
        model,
        api_key,
        engine,
        wav_bytes,
        language,
        decode,
        &SttRetryConfig::default(),
        cancel,
    )
    .await
}

/// Like [`post_audio`], with an explicit [`SttRetryConfig`] governing `429`/`503`
/// busy retries (honoring `auto_retry_failed=false` when disabled and aborting
/// immediately when `cancel` fires during either upload or backoff sleep).
#[allow(clippy::too_many_arguments)]
pub async fn post_audio_with_retry(
    client: &Client,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    engine: Option<LocalSttEngine>,
    wav_bytes: Vec<u8>,
    language: Option<&str>,
    decode: RemoteDecodeOptions,
    retry_policy: &SttRetryConfig,
    cancel: &CancellationToken,
) -> AppResult<VerboseJson> {
    let url = format!("{}/v1/audio/transcriptions", base_url);

    // Anti-hallucination defaults match the local Whisper path (`temperature=0.0`,
    // `condition_on_previous_text=false`). When a retry supplies alternate decode
    // params (`no_context: Some(false)` or `best_of > 1`), forward them so the
    // remote server runs a genuinely distinct decode pass instead of an identical
    // deterministic retry.
    let condition_on_previous_text = match decode.no_context {
        Some(false) => "true",
        _ => "false",
    };
    let retry_best_of = decode.best_of.filter(|&n| n > 1);
    let temperature = if retry_best_of.is_some() {
        "0.2"
    } else {
        "0.0"
    };
    let normalized_language = crate::whisper::normalize_whisper_language(language);

    let started = tokio::time::Instant::now();
    let busy_deadline = started + retry_policy.busy_max_wait;
    let mut busy_attempt: u32 = 0;

    let resp = loop {
        if cancel.is_cancelled() {
            return Err(AppError::Cancelled);
        }

        // Build multipart form fresh on each attempt (`Form` is consumed by send).
        let mut form = Form::new()
            .part(
                "file",
                Part::bytes(wav_bytes.clone())
                    .file_name("audio.wav")
                    .mime_str("audio/wav")
                    .map_err(|e| AppError::stt_provider(format!("multipart error: {}", e)))?,
            )
            .text("model", model.to_string())
            .text("response_format", "verbose_json")
            .text("timestamp_granularities[]", "word")
            .text("temperature", temperature)
            .text("condition_on_previous_text", condition_on_previous_text);

        if let Some(best_of) = retry_best_of {
            form = form.text("best_of", best_of.to_string());
        }

        if let Some(ref normalized) = normalized_language {
            // whisper.cpp's HTTP server rejects BCP-47 tags with a region/script
            // suffix (e.g. "en-US") and is case-sensitive on ISO language codes —
            // `whisper_lang_id` returns -1 and the server crashes, surfacing as
            // 502/EOF. `normalize_whisper_language` trims, lowercases, drops empty
            // or "auto", strips region/script suffixes, and preserves 3-letter
            // codes such as "yue"/"haw".
            form = form.text("language", normalized.clone());
        }

        // Build request with optional auth
        let mut req = client.post(&url).multipart(form);
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            req = req.header("Authorization", format!("Bearer {}", key));
        }
        if let Some(engine) = engine {
            req = req.header("x-ferriscribe-stt-engine", engine.as_str());
        }

        // Drive the HTTP send concurrently with the cancellation token.
        // With `biased;`, the cancel branch is checked first on each poll so a
        // mid-flight cancellation is observed promptly. Dropping the request future
        // tears down the underlying reqwest connection at the TCP layer.
        let resp = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(AppError::Cancelled);
            }
            result = req.send() => {
                result.map_err(|e| {
                    use medical_core::preflight::classify_reqwest_error;
                    match classify_reqwest_error(&e) {
                        Some(reason) => AppError::EndpointOffline {
                            service: ServiceKind::RemoteStt,
                            endpoint: base_url.to_string(),
                            reason,
                            provider_name: "Whisper STT".into(),
                        },
                        None => AppError::stt_provider(format!("Whisper request failed: {}", e)),
                    }
                })?
            }
        };

        let status = resp.status();
        if (status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE)
            && !retry_policy.busy_max_wait.is_zero()
        {
            let now = tokio::time::Instant::now();
            if now < busy_deadline {
                let delay = match parse_retry_after(resp.headers()) {
                    Some(d) => std::cmp::min(d, retry_policy.retry_after_cap),
                    None => retry_policy.delay_for_attempt(busy_attempt),
                };
                let budget_left = busy_deadline.saturating_duration_since(now);
                if delay < budget_left {
                    busy_attempt += 1;
                    notify_stt_wait(SttWaitEvent::BusyRetry {
                        attempt: busy_attempt,
                        delay_secs: delay.as_secs().max(1),
                        status_code: status.as_u16(),
                    });
                    tracing::info!(
                        attempt = busy_attempt,
                        delay_ms = delay.as_millis() as u64,
                        status = status.as_u16(),
                        "Remote STT server busy, waiting before retry"
                    );
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AppError::Cancelled),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
            }
        }

        break resp;
    };

    // Handle HTTP errors
    let status = resp.status();

    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        // The auth proxy at crates/sharing/src/auth_proxy.rs tags its 401s
        // with `x-auth-reason: unknown-token` when the bearer doesn't match
        // any non-revoked row — the orphaned-pairing case (office server
        // rebuilt after pair). Surface a specific re-pair instruction in
        // that case; fall back to a generic auth-failure message otherwise.
        // The header values are a contract with the proxy; do not change
        // without coordinating the producer side.
        let reason = resp
            .headers()
            .get("x-auth-reason")
            .and_then(|v| v.to_str().ok());
        let msg = match reason {
            Some("unknown-token") => {
                "Office server no longer recognizes this client \u{2014} please re-pair (Settings \u{2192} Sharing \u{2192} Unpair, then scan a fresh code from the office machine)."
            }
            _ => {
                "Whisper server rejected authentication \u{2014} re-pair the client if the office server was reinstalled."
            }
        };
        return Err(AppError::stt_provider(msg.to_string()));
    }

    if status.is_client_error() {
        // Contract with the office proxy: the engine this client saved is
        // no longer installed there. Name the fix instead of a bare 400.
        if resp
            .headers()
            .get("x-proxy-reason")
            .and_then(|v| v.to_str().ok())
            == Some("engine-unavailable")
        {
            return Err(AppError::stt_provider(
                "The office server no longer offers the selected transcription engine \u{2014} choose another under Settings \u{2192} Audio.",
            ));
        }
        return Err(AppError::stt_provider(format!(
            "Whisper server rejected request: {}",
            status
        )));
    }

    if status.is_server_error() {
        // The auth proxy (crates/sharing/src/auth_proxy.rs) tags its
        // backend-unreachable 502s with `x-proxy-reason: backend-unreachable`
        // Use a fixed diagnostic: backend bodies may contain recognized speech.
        // The reason header is a contract with the Office Sharing proxy.
        if let Some(reason) = resp
            .headers()
            .get("x-proxy-reason")
            .and_then(|v| v.to_str().ok())
            && reason == "backend-unreachable"
        {
            let msg =
                "Office STT server is down — restart Sharing on the office machine.".to_string();
            return Err(AppError::stt_provider(msg));
        }
        return Err(AppError::stt_provider(format!(
            "Whisper server internal error: {}",
            status
        )));
    }

    if status.is_redirection() {
        return Err(AppError::stt_provider(format!(
            "STT server returned unexpected redirect ({}) \u{2014} redirects are disabled",
            status
        )));
    }

    if !status.is_success() {
        return Err(AppError::stt_provider(format!(
            "STT server returned unexpected HTTP status: {}",
            status
        )));
    }

    let engine = resp
        .headers()
        .get("x-ferriscribe-stt-engine")
        .and_then(|v| v.to_str().ok())
        .filter(|v| matches!(*v, "cohere" | "whisper"))
        .map(str::to_owned);
    // Body parsing is also awaited under cancellation — large/slow responses
    // shouldn't pin the caller after they've asked to bail out.
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(AppError::Cancelled),
        result = resp.json::<VerboseJson>() => result.map(|mut parsed| { parsed.engine = engine; parsed }).map_err(|_| {
            AppError::stt_provider("Unexpected response from STT server")
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn verbose_body() -> serde_json::Value {
        serde_json::json!({
            "text": "Hello patient.",
            "segments": [
                { "start": 0.0, "end": 1.0, "text": "Hello patient." }
            ],
            "language": "en",
            "duration": 1.0
        })
    }

    #[tokio::test]
    async fn authorization_header_sent_when_api_key_present() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("Authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            Some("sk-test"),
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
    }

    /// Regression: whisper.cpp's HTTP server crashes on BCP-47 tags like
    /// "en-US" (whisper_lang_id returns -1). We must normalize to the bare
    /// 2-letter ISO-639-1 code before sending. We assert this with wiremock's
    /// body-contains matcher on the raw multipart payload — the normalized
    /// "language=en" field must be present and the raw "en-US" tag must not.
    #[tokio::test]
    async fn bcp47_language_normalized_to_iso_639_1_for_remote() {
        use wiremock::matchers::body_string_contains;

        let server = MockServer::start().await;
        // Positive assertion: the multipart body contains the normalized
        // language field. The trailing CRLF is part of the multipart framing
        // so it discriminates "en\r\n" from "en-US\r\n".
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(body_string_contains("name=\"language\"\r\n\r\nen\r\n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            // The buggy code forwarded this verbatim; whisper.cpp then crashed.
            Some("en-US"),
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(
            result.is_ok(),
            "expected request to match normalized 'language=en' field; \
             wiremock did not see it — got: {result:?}",
        );

        // Negative assertion via a second server: if the buggy 'en-US' value
        // were sent, this mock (which only matches the un-normalized tag)
        // would fire. wiremock returns 404 by default, so a non-2xx response
        // here is the success condition.
        let neg_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(body_string_contains("name=\"language\"\r\n\r\nen-US\r\n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&neg_server)
            .await;

        let neg_result = post_audio(
            &client,
            &neg_server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            Some("en-US"),
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(
            neg_result.is_err(),
            "BCP-47 tag 'en-US' leaked through to the remote server (would crash whisper.cpp)",
        );
    }

    #[tokio::test]
    async fn no_authorization_header_when_api_key_absent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("Authorization"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
    }

    #[tokio::test]
    async fn http_401_with_unknown_token_reason_maps_to_repair_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(401).insert_header("x-auth-reason", "unknown-token"),
            )
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            Some("bad-key"),
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("no longer recognizes"), "got: {}", err_msg);
    }

    #[tokio::test]
    async fn http_401_without_reason_header_maps_to_generic_auth_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            Some("bad-key"),
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("rejected authentication"),
            "got: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn http_503_maps_to_server_internal_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio_with_retry(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &SttRetryConfig::disabled(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("internal error"), "got: {}", err_msg);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn busy_503_and_429_retry_then_succeed_and_notify_observer() {
        use std::sync::{Arc, Mutex};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "0"))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&server)
            .await;

        let policy = SttRetryConfig {
            busy_max_wait: Duration::from_secs(2),
            initial_delay: Duration::from_millis(15),
            max_delay: Duration::from_millis(40),
            retry_after_cap: Duration::from_millis(50),
        };
        let seen: Arc<Mutex<Vec<SttWaitEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen);
        let parsed = with_stt_wait_observer(
            Arc::new(move |ev| seen_c.lock().unwrap().push(ev)),
            post_audio_with_retry(
                &Client::new(),
                &server.uri(),
                "whisper-1",
                None,
                None,
                vec![0u8; 100],
                None,
                RemoteDecodeOptions::default(),
                &policy,
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("must recover after busy 503/429");

        assert_eq!(parsed.text.as_deref(), Some("Hello patient."));
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(
            events[0],
            SttWaitEvent::BusyRetry {
                attempt: 1,
                delay_secs: 1,
                status_code: 503,
            }
        );
    }

    #[tokio::test]
    async fn busy_retry_aborts_immediately_when_cancelled_mid_backoff() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "10"))
            .mount(&server)
            .await;

        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            cancel_trigger.cancel();
        });

        let started = std::time::Instant::now();
        let err = post_audio_with_retry(
            &Client::new(),
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &SttRetryConfig::default(),
            &cancel,
        )
        .await
        .expect_err("must cancel mid-backoff");
        assert!(matches!(err, AppError::Cancelled), "got: {err:?}");
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn http_500_never_echoes_server_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("model load failed"))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("500"), "status code missing: {}", err_msg);
        assert!(
            !err_msg.contains("model load failed"),
            "server body must stay private"
        );
    }

    #[tokio::test]
    async fn malformed_json_maps_to_parse_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_err());
        let err = result.unwrap_err();
        let err_msg = err.to_string();
        assert!(err_msg.contains("Unexpected response"), "got: {}", err_msg);
    }

    /// The client's chosen engine rides `x-ferriscribe-stt-engine` so an
    /// office server with two installed engines can route the request
    /// without mutating its own active engine.
    #[tokio::test]
    async fn requested_engine_rides_the_stt_engine_header() {
        use medical_core::types::settings::LocalSttEngine;
        for engine in [LocalSttEngine::Whisper, LocalSttEngine::Cohere] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .and(header("x-ferriscribe-stt-engine", engine.as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
                .mount(&server)
                .await;

            let client = Client::new();
            let result = post_audio(
                &client,
                &server.uri(),
                "whisper-1",
                None,
                Some(engine),
                vec![0u8; 100],
                None,
                RemoteDecodeOptions::default(),
                &CancellationToken::new(),
            )
            .await;

            assert!(result.is_ok(), "{engine:?}: expected ok, got: {result:?}");
        }
    }

    /// `None` = follow the server's active engine: no header at all, exactly
    /// the v0.88.x wire shape an older server expects.
    #[tokio::test]
    async fn no_engine_header_when_none_requested() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(header_exists("x-ferriscribe-stt-engine"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .mount(&server)
            .await;

        let client = Client::new();
        let result = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_ok(), "expected ok, got: {:?}", result);
    }

    /// The office server has dropped the engine this client saved: say what
    /// to do, instead of an opaque "rejected request: 400".
    #[tokio::test]
    async fn engine_unavailable_names_the_fix() {
        use medical_core::types::settings::LocalSttEngine;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(400).insert_header("x-proxy-reason", "engine-unavailable"),
            )
            .mount(&server)
            .await;

        let err = post_audio(
            &Client::new(),
            &server.uri(),
            "whisper-1",
            None,
            Some(LocalSttEngine::Cohere),
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("no longer offers"), "got: {msg}");
    }

    /// The RESPONSE header stays authoritative: what the server actually
    /// served decides word-span diarization and repetition bypass, never
    /// what the client asked for.
    #[tokio::test]
    async fn response_engine_header_is_authoritative_over_the_request() {
        use medical_core::types::settings::LocalSttEngine;
        for (requested, served) in [
            (LocalSttEngine::Cohere, "whisper"),
            (LocalSttEngine::Whisper, "cohere"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .and(header("x-ferriscribe-stt-engine", requested.as_str()))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("x-ferriscribe-stt-engine", served)
                        .set_body_json(verbose_body()),
                )
                .mount(&server)
                .await;

            let client = Client::new();
            let parsed = post_audio(
                &client,
                &server.uri(),
                "whisper-1",
                None,
                Some(requested),
                vec![0u8; 100],
                None,
                RemoteDecodeOptions::default(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();

            assert_eq!(
                parsed.engine.as_deref(),
                Some(served),
                "requested {requested:?}"
            );
        }
    }

    #[tokio::test]
    async fn language_normalization_lowercases_preserves_three_letter_and_omits_auto() {
        use wiremock::matchers::body_string_contains;

        // Uppercase BCP-47 "EN-US" must be lowercased to "en".
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(body_string_contains("name=\"language\"\r\n\r\nen\r\n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&server)
            .await;
        post_audio(
            &Client::new(),
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            Some(" EN-US "),
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .expect("uppercase EN-US should normalize to lowercase en");

        // 3-letter ISO-639-3 code "yue-HK" must preserve "yue".
        let server_yue = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(body_string_contains("name=\"language\"\r\n\r\nyue\r\n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&server_yue)
            .await;
        post_audio(
            &Client::new(),
            &server_yue.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            Some("yue-HK"),
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .expect("3-letter code yue-HK should normalize to yue");

        // "auto" and "-US" must omit the language field altogether.
        let server_auto = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(|req: &wiremock::Request| {
                !String::from_utf8_lossy(&req.body).contains("name=\"language\"")
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(2)
            .mount(&server_auto)
            .await;
        for lang in ["auto", "-US"] {
            post_audio(
                &Client::new(),
                &server_auto.uri(),
                "whisper-1",
                None,
                None,
                vec![0u8; 100],
                Some(lang),
                RemoteDecodeOptions::default(),
                &CancellationToken::new(),
            )
            .await
            .unwrap_or_else(|e| panic!("expected language field omitted for {lang:?}, got {e}"));
        }
    }

    #[tokio::test]
    async fn redirect_response_is_rejected_without_following_or_echoing_location() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "https://evil.example.com/exfiltrate")
                    .set_body_string("secret redirect body"),
            )
            .mount(&server)
            .await;

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let err = post_audio(
            &client,
            &server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("302 redirect must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("redirect"),
            "expected redirect error, got: {msg}"
        );
        assert!(!msg.contains("evil.example.com"), "must not echo Location");
        assert!(!msg.contains("secret redirect body"), "must not echo body");
    }

    #[tokio::test]
    async fn decode_options_forward_no_context_and_best_of_on_hallucination_retry() {
        use wiremock::matchers::body_string_contains;

        // Default pass: temperature=0.0, condition_on_previous_text=false, no best_of.
        let default_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(body_string_contains("name=\"temperature\"\r\n\r\n0.0\r\n"))
            .and(body_string_contains(
                "name=\"condition_on_previous_text\"\r\n\r\nfalse\r\n",
            ))
            .and(|req: &wiremock::Request| {
                !String::from_utf8_lossy(&req.body).contains("name=\"best_of\"")
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&default_server)
            .await;

        post_audio(
            &Client::new(),
            &default_server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .expect("default decode options should match");

        // Retry pass (best_of=5, no_context=false): varies decode params.
        let retry_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .and(body_string_contains("name=\"temperature\"\r\n\r\n0.2\r\n"))
            .and(body_string_contains(
                "name=\"condition_on_previous_text\"\r\n\r\ntrue\r\n",
            ))
            .and(body_string_contains("name=\"best_of\"\r\n\r\n5\r\n"))
            .respond_with(ResponseTemplate::new(200).set_body_json(verbose_body()))
            .expect(1)
            .mount(&retry_server)
            .await;

        post_audio(
            &Client::new(),
            &retry_server.uri(),
            "whisper-1",
            None,
            None,
            vec![0u8; 100],
            None,
            RemoteDecodeOptions {
                best_of: Some(5),
                no_context: Some(false),
            },
            &CancellationToken::new(),
        )
        .await
        .expect("retry decode options should forward best_of, temperature=0.2, condition_on_previous_text=true");
    }
}
