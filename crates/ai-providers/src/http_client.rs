//! Shared HTTP client infrastructure with retry support.
//!
//! This module provides the building blocks for resilient HTTP communication
//! with local AI providers:
//!
//! - [`RetryConfig`] — exponential-backoff configuration with jitter,
//!   constructible from user-facing [`AppConfig`] settings.
//! - [`send_with_retry`] — wraps any request factory with retry/backoff
//!   logic, honoring `Retry-After` headers and classifying outcomes via
//!   [`RetryDecision`].
//! - [`classify_status`], [`classify_error`], [`classify`] — retry
//!   classification helpers distinguishing transient (retryable) from
//!   permanent (non-retryable) failures.
//!
//! [`AppConfig`]: medical_core::types::settings::AppConfig

use rand::Rng;
use std::sync::Arc;
use std::time::Duration;

use medical_core::types::settings::AppConfig;

/// Default total wall-clock budget for retrying busy (`429` / `503`) responses.
pub const DEFAULT_BUSY_MAX_WAIT: Duration = Duration::from_secs(90);
/// Default initial backoff before retrying a busy (`429` / `503`) response.
pub const DEFAULT_BUSY_INITIAL_DELAY: Duration = Duration::from_secs(2);
/// Default per-attempt delay cap for busy (`429` / `503`) retries (without `Retry-After`).
pub const DEFAULT_BUSY_MAX_DELAY: Duration = Duration::from_secs(10);
/// Default cap applied to server-supplied `Retry-After` headers on busy retries.
pub const DEFAULT_BUSY_RETRY_AFTER_CAP: Duration = Duration::from_secs(30);

/// PHI-safe wait/retry notification emitted while an HTTP request is waiting on
/// a busy local AI server (`429` / `503`). Contains only attempt counters,
/// wait durations, and HTTP status codes — never prompts or responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitEvent {
    /// Server returned `429` or `503`; client is backing off before retrying.
    BusyRetry {
        attempt: u32,
        delay_secs: u64,
        status_code: u16,
    },
}

/// Callback receiving PHI-safe [`WaitEvent`] notifications for the current task.
pub type WaitObserver = Arc<dyn Fn(WaitEvent) + Send + Sync>;

tokio::task_local! {
    static WAIT_OBSERVER: WaitObserver;
}

/// Run `fut` with a task-local [`WaitObserver`] that receives [`WaitEvent`]s
/// whenever [`send_with_retry_budget`] backs off on a busy (`429` / `503`) response.
pub async fn with_wait_observer<F, T>(observer: WaitObserver, fut: F) -> T
where
    F: std::future::Future<Output = T>,
{
    WAIT_OBSERVER.scope(observer, fut).await
}

fn notify_wait(event: WaitEvent) {
    let _ = WAIT_OBSERVER.try_with(|obs| obs(event));
}

/// Configuration for exponential-backoff retry logic.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    pub max_retries: u32,
    pub initial_delay: Duration,
    pub backoff_factor: f64,
    pub max_delay: Duration,
    /// Total wall-clock budget for busy (`429` / `503`) retries. `Duration::ZERO`
    /// disables busy retries.
    pub busy_max_wait: Duration,
    /// Initial delay before retrying a busy (`429` / `503`) response.
    pub busy_initial_delay: Duration,
    /// Per-attempt delay cap for busy (`429` / `503`) retries without `Retry-After`.
    pub busy_max_delay: Duration,
    /// Cap applied to server-supplied `Retry-After` on busy (`429` / `503`) retries.
    pub busy_retry_after_cap: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_delay: Duration::from_secs(1),
            backoff_factor: 2.0,
            max_delay: Duration::from_secs(30),
            busy_max_wait: DEFAULT_BUSY_MAX_WAIT,
            busy_initial_delay: DEFAULT_BUSY_INITIAL_DELAY,
            busy_max_delay: DEFAULT_BUSY_MAX_DELAY,
            busy_retry_after_cap: DEFAULT_BUSY_RETRY_AFTER_CAP,
        }
    }
}

impl RetryConfig {
    /// Policy with all retries (both transient and busy) disabled.
    pub fn disabled() -> Self {
        Self {
            max_retries: 0,
            busy_max_wait: Duration::ZERO,
            ..Self::default()
        }
    }

    /// Return the delay to wait before transient `attempt` (0-indexed).
    pub fn delay_for_attempt(&self, attempt: u32) -> Duration {
        let millis =
            self.initial_delay.as_millis() as f64 * self.backoff_factor.powi(attempt as i32);
        let capped = millis.min(self.max_delay.as_millis() as f64) as u64;
        Duration::from_millis(capped)
    }

    /// Return the delay to wait before busy (`429`/`503`) `attempt` (0-indexed):
    /// 2 s → 4 s → 8 s → 10 s cap by default.
    pub fn busy_delay_for_attempt(&self, attempt: u32) -> Duration {
        let millis =
            self.busy_initial_delay.as_millis() as f64 * self.backoff_factor.powi(attempt as i32);
        let capped = millis.min(self.busy_max_delay.as_millis() as f64) as u64;
        Duration::from_millis(capped)
    }

    /// Construct policy from user-facing AppConfig settings.
    /// `auto_retry_failed=false` (or `max_retry_attempts=0`) disables all HTTP
    /// retries, including busy (`429`/`503`) retries.
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        if !cfg.auto_retry_failed || cfg.max_retry_attempts == 0 {
            return Self::disabled();
        }
        Self {
            max_retries: cfg.max_retry_attempts,
            ..Self::default()
        }
    }

    /// Apply ±25% jitter to a base delay.
    /// Returned duration ∈ [0.75 × base, 1.25 × base].
    /// Caller passes its own RNG so tests can use a seeded one.
    pub fn jittered<R: Rng + ?Sized>(&self, base: Duration, rng: &mut R) -> Duration {
        if base.is_zero() {
            return base;
        }
        let factor = rng.random_range(0.75..=1.25);
        let millis = (base.as_millis() as f64 * factor) as u64;
        Duration::from_millis(millis)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Retry classification
// ─────────────────────────────────────────────────────────────────────────────

/// The classification of a single request outcome for retry decisions.
#[derive(Debug, Clone, PartialEq)]
pub enum RetryDecision {
    /// 2xx — done.
    Success,
    /// Non-retryable error — return immediately.
    Permanent,
    /// Short-schedule transient failure (`408`/`500`/`502`/`504` or transport).
    Transient,
    /// Short-schedule transient failure with a server-specified delay (`Retry-After`).
    TransientWithDelay(Duration),
    /// Server busy / overloaded (`429`/`503`) — uses the longer busy-wait schedule.
    Busy,
    /// Server busy (`429`/`503`) with a server-specified `Retry-After` delay.
    BusyWithDelay(Duration),
}

/// Parse a `Retry-After` HTTP header.
/// Supports `delta-seconds` (RFC 7231 § 7.1.3). Returns `None` if absent,
/// not a valid integer, or HTTP-date format (HTTP-date is intentionally
/// unsupported — local providers do not send it).
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let v = headers.get(reqwest::header::RETRY_AFTER)?;
    let s = v.to_str().ok()?;
    s.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Classify an HTTP status (with response headers) for retry purposes.
///
/// `429` and `503` classify as [`RetryDecision::Busy`] / [`RetryDecision::BusyWithDelay`]
/// so busy local inference servers get the longer 90 s busy-wait retry budget,
/// while `408`, `500`, `502`, `504` stay on the short `max_retries` schedule.
pub fn classify_status(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> RetryDecision {
    if status.is_success() {
        return RetryDecision::Success;
    }
    if matches!(status.as_u16(), 429 | 503) {
        return match parse_retry_after(headers) {
            Some(d) => RetryDecision::BusyWithDelay(d),
            None => RetryDecision::Busy,
        };
    }
    let transient = matches!(status.as_u16(), 408 | 500 | 502 | 504);
    if !transient {
        return RetryDecision::Permanent;
    }
    if let Some(d) = parse_retry_after(headers) {
        RetryDecision::TransientWithDelay(d)
    } else {
        RetryDecision::Transient
    }
}

/// Classify a transport-level error from `reqwest`.
///
/// Connection-refused (`is_connect()`) is treated as **Permanent** — the
/// local provider isn't running, and retrying for 7 s won't change that.
/// Timeouts are also **Permanent**: a timed-out completion usually means
/// the model is still generating (reasoning/"thinking" models can spend
/// many minutes before their first visible output). Re-issuing the request
/// would start another full-length generation server-side while the client
/// waits out the entire timeout again — strictly worse than failing fast
/// with a clear error.
/// Body/decode errors mean the server returned malformed data — Permanent.
pub fn classify_error(err: &reqwest::Error) -> RetryDecision {
    if err.is_connect() {
        return RetryDecision::Permanent;
    }
    if err.is_timeout() {
        return RetryDecision::Permanent;
    }
    if err.is_body() || err.is_decode() {
        return RetryDecision::Permanent;
    }
    if err.is_request() {
        return RetryDecision::Transient;
    }
    RetryDecision::Permanent
}

/// Classify a `Result<reqwest::Response, reqwest::Error>` for retry purposes.
pub fn classify(result: &Result<reqwest::Response, reqwest::Error>) -> RetryDecision {
    match result {
        Ok(r) => classify_status(r.status(), r.headers()),
        Err(e) => classify_error(e),
    }
}

/// Send a request with retry/backoff per the configured policy.
///
/// `factory` is invoked fresh on each attempt because `reqwest::RequestBuilder`
/// is consumed by `.send()`. Delegates to [`send_with_retry_budget`] with no
/// external feature deadline.
pub async fn send_with_retry<F>(
    policy: &RetryConfig,
    factory: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn() -> reqwest::RequestBuilder + Send,
{
    send_with_retry_budget(policy, None, move |_| factory()).await
}

/// Send a request with retry/backoff bounded by an optional absolute `deadline`
/// (distinct from `policy.busy_max_wait`).
///
/// - `factory` receives `remaining: Option<Duration>` (time left until
///   `deadline`, if any) so non-streaming callers can pass `.timeout(remaining)`
///   to bound every attempt, while streaming callers can keep
///   `STREAM_TOTAL_TIMEOUT` on the request builder and rely on an outer
///   `tokio::time::timeout` around this call.
/// - `429` / `503` responses retry within `min(started + policy.busy_max_wait, deadline)`
///   using the longer busy backoff schedule (default 2 s → 4 s → 8 s → 10 s cap,
///   `Retry-After` capped at 30 s) and emit [`WaitEvent::BusyRetry`] through any
///   active [`with_wait_observer`].
/// - `408` / `500` / `502` / `504` responses retry up to `policy.max_retries`
///   using the shorter transient backoff schedule.
/// - No retry sleep is started if sleeping would leave zero time before the
///   effective ceiling. Dropping the future cancels any in-progress sleep
///   immediately.
pub async fn send_with_retry_budget<F>(
    policy: &RetryConfig,
    deadline: Option<tokio::time::Instant>,
    factory: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn(Option<Duration>) -> reqwest::RequestBuilder + Send,
{
    use rand::rng;

    let started = tokio::time::Instant::now();
    let busy_deadline = started + policy.busy_max_wait;
    let mut transient_attempt: u32 = 0;
    let mut busy_attempt: u32 = 0;

    loop {
        let remaining = deadline.map(|d| {
            d.saturating_duration_since(tokio::time::Instant::now())
                .max(Duration::from_millis(1))
        });
        let result = factory(remaining).send().await;
        let decision = classify(&result);
        let now = tokio::time::Instant::now();

        match decision {
            RetryDecision::Success => {
                let total_retries = transient_attempt + busy_attempt;
                if total_retries > 0 {
                    tracing::info!(
                        attempts = total_retries + 1,
                        "AI provider recovered after retries",
                    );
                }
                return result;
            }
            RetryDecision::Permanent => return result,
            RetryDecision::Transient | RetryDecision::TransientWithDelay(_) => {
                if transient_attempt >= policy.max_retries {
                    return result;
                }
                let delay = match decision {
                    RetryDecision::TransientWithDelay(server_delay) => {
                        std::cmp::min(server_delay, policy.max_delay)
                    }
                    _ => policy.jittered(policy.delay_for_attempt(transient_attempt), &mut rng()),
                };
                if let Some(d) = deadline
                    && now + delay >= d
                {
                    return result;
                }
                let status = result
                    .as_ref()
                    .ok()
                    .map(|r| r.status().as_u16())
                    .unwrap_or(0);
                tracing::info!(
                    attempt = transient_attempt + 1,
                    max = policy.max_retries + 1,
                    delay_ms = delay.as_millis() as u64,
                    status,
                    "AI provider transient failure, retrying",
                );
                tokio::time::sleep(delay).await;
                transient_attempt += 1;
            }
            RetryDecision::Busy | RetryDecision::BusyWithDelay(_) => {
                if policy.max_retries == 0 || policy.busy_max_wait.is_zero() {
                    return result;
                }
                let effective_cap = match deadline {
                    Some(d) => std::cmp::min(busy_deadline, d),
                    None => busy_deadline,
                };
                if now >= effective_cap {
                    return result;
                }
                let delay = match decision {
                    RetryDecision::BusyWithDelay(server_delay) => {
                        std::cmp::min(server_delay, policy.busy_retry_after_cap)
                    }
                    _ => policy.jittered(policy.busy_delay_for_attempt(busy_attempt), &mut rng()),
                };
                let budget_left = effective_cap.saturating_duration_since(now);
                if delay >= budget_left {
                    return result;
                }
                let status = result
                    .as_ref()
                    .ok()
                    .map(|r| r.status().as_u16())
                    .unwrap_or(503);
                busy_attempt += 1;
                notify_wait(WaitEvent::BusyRetry {
                    attempt: busy_attempt,
                    delay_secs: delay.as_secs().max(1),
                    status_code: status,
                });
                tracing::info!(
                    attempt = busy_attempt,
                    delay_ms = delay.as_millis() as u64,
                    status,
                    "AI provider busy, waiting before retry",
                );
                tokio::time::sleep(delay).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exponential_backoff() {
        let cfg = RetryConfig::default();
        assert_eq!(cfg.delay_for_attempt(0), Duration::from_secs(1));
        assert_eq!(cfg.delay_for_attempt(1), Duration::from_secs(2));
        assert_eq!(cfg.delay_for_attempt(2), Duration::from_secs(4));
    }

    #[test]
    fn caps_at_max() {
        let cfg = RetryConfig::default();
        // attempt 10: 1 * 2^10 = 1024 s, capped at 30 s
        assert_eq!(cfg.delay_for_attempt(10), Duration::from_secs(30));
    }

    #[test]
    fn from_app_config_disabled_zero_retries() {
        use medical_core::types::settings::AppConfig;
        let mut cfg = AppConfig::default();
        cfg.auto_retry_failed = false;
        cfg.max_retry_attempts = 5;
        let policy = RetryConfig::from_app_config(&cfg);
        assert_eq!(policy.max_retries, 0);
        assert_eq!(policy.busy_max_wait, Duration::ZERO);
    }

    #[test]
    fn from_app_config_reads_max_attempts() {
        use medical_core::types::settings::AppConfig;
        let mut cfg = AppConfig::default();
        cfg.auto_retry_failed = true;
        cfg.max_retry_attempts = 5;
        let policy = RetryConfig::from_app_config(&cfg);
        assert_eq!(policy.max_retries, 5);
        assert_eq!(policy.initial_delay, Duration::from_secs(1));
        assert!((policy.backoff_factor - 2.0).abs() < f64::EPSILON);
        assert_eq!(policy.max_delay, Duration::from_secs(30));
        assert_eq!(policy.busy_max_wait, DEFAULT_BUSY_MAX_WAIT);
    }

    #[test]
    fn from_app_config_default_uses_three_retries() {
        use medical_core::types::settings::AppConfig;
        let cfg = AppConfig::default();
        let policy = RetryConfig::from_app_config(&cfg);
        // AppConfig defaults: auto_retry_failed=true, max_retry_attempts=3.
        assert_eq!(policy.max_retries, 3);
        assert_eq!(policy.busy_max_wait, Duration::from_secs(90));
        assert_eq!(policy.busy_delay_for_attempt(0), Duration::from_secs(2));
        assert_eq!(policy.busy_delay_for_attempt(1), Duration::from_secs(4));
        assert_eq!(policy.busy_delay_for_attempt(2), Duration::from_secs(8));
        assert_eq!(policy.busy_delay_for_attempt(3), Duration::from_secs(10));
    }

    #[test]
    fn jittered_within_25_percent_band() {
        use rand::SeedableRng;
        use rand::rngs::StdRng;
        let cfg = RetryConfig::default();
        let base = Duration::from_millis(1000);
        let mut rng = StdRng::seed_from_u64(42);
        for i in 0..1000 {
            let j = cfg.jittered(base, &mut rng);
            assert!(
                j >= Duration::from_millis(750),
                "iter {i}: got {j:?}, expected >= 750ms"
            );
            assert!(
                j <= Duration::from_millis(1250),
                "iter {i}: got {j:?}, expected <= 1250ms"
            );
        }
    }

    #[test]
    fn jittered_zero_base_is_zero() {
        use rand::SeedableRng;
        use rand::rngs::StdRng;
        let cfg = RetryConfig::default();
        let mut rng = StdRng::seed_from_u64(0);
        assert_eq!(cfg.jittered(Duration::ZERO, &mut rng), Duration::ZERO);
    }

    #[test]
    fn jittered_distribution_spans_band() {
        // Sanity check: over many samples, both halves of the band are visited.
        use rand::SeedableRng;
        use rand::rngs::StdRng;
        let cfg = RetryConfig::default();
        let base = Duration::from_millis(1000);
        let mut rng = StdRng::seed_from_u64(123);
        let mut saw_below = false;
        let mut saw_above = false;
        for _ in 0..500 {
            let j = cfg.jittered(base, &mut rng);
            if j < base {
                saw_below = true;
            }
            if j > base {
                saw_above = true;
            }
        }
        assert!(saw_below, "expected at least one jittered sample < base");
        assert!(saw_above, "expected at least one jittered sample > base");
    }

    fn make_headers(retry_after: Option<&str>) -> reqwest::header::HeaderMap {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut h = HeaderMap::new();
        if let Some(v) = retry_after {
            h.insert(
                reqwest::header::RETRY_AFTER,
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn parse_retry_after_seconds() {
        let h = make_headers(Some("30"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));
    }

    #[test]
    fn parse_retry_after_missing_returns_none() {
        let h = make_headers(None);
        assert_eq!(parse_retry_after(&h), None);
    }

    #[test]
    fn parse_retry_after_malformed_returns_none() {
        let h = make_headers(Some("banana"));
        assert_eq!(parse_retry_after(&h), None);
    }

    #[test]
    fn parse_retry_after_unparseable_http_date_returns_none() {
        // HTTP-date support is deliberately not implemented (see plan scope reduction).
        let h = make_headers(Some("Sun, 06 Nov 1994 08:49:37 GMT"));
        assert_eq!(parse_retry_after(&h), None);
    }

    #[test]
    fn parse_retry_after_zero_seconds() {
        let h = make_headers(Some("0"));
        assert_eq!(parse_retry_after(&h), Some(Duration::ZERO));
    }

    #[test]
    fn classify_status_2xx_success() {
        let h = make_headers(None);
        assert_eq!(
            classify_status(reqwest::StatusCode::OK, &h),
            RetryDecision::Success
        );
        assert_eq!(
            classify_status(reqwest::StatusCode::CREATED, &h),
            RetryDecision::Success
        );
        assert_eq!(
            classify_status(reqwest::StatusCode::NO_CONTENT, &h),
            RetryDecision::Success
        );
    }

    #[test]
    fn classify_status_503_busy() {
        let h = make_headers(None);
        assert_eq!(
            classify_status(reqwest::StatusCode::SERVICE_UNAVAILABLE, &h),
            RetryDecision::Busy
        );
    }

    #[test]
    fn classify_status_503_with_retry_after() {
        let h = make_headers(Some("5"));
        assert_eq!(
            classify_status(reqwest::StatusCode::SERVICE_UNAVAILABLE, &h),
            RetryDecision::BusyWithDelay(Duration::from_secs(5))
        );
    }

    #[test]
    fn classify_status_429_with_retry_after() {
        let h = make_headers(Some("2"));
        assert_eq!(
            classify_status(reqwest::StatusCode::TOO_MANY_REQUESTS, &h),
            RetryDecision::BusyWithDelay(Duration::from_secs(2))
        );
    }

    #[test]
    fn classify_status_408_transient() {
        let h = make_headers(None);
        assert_eq!(
            classify_status(reqwest::StatusCode::REQUEST_TIMEOUT, &h),
            RetryDecision::Transient
        );
    }

    #[test]
    fn classify_status_500_502_504_transient() {
        let h = make_headers(None);
        for code in [500u16, 502, 504] {
            let s = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_status(s, &h),
                RetryDecision::Transient,
                "code {code}"
            );
        }
    }

    #[test]
    fn classify_status_permanent_4xx() {
        let h = make_headers(None);
        for code in [400u16, 401, 403, 404, 405, 409, 410, 413, 414, 415, 422] {
            let s = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_status(s, &h),
                RetryDecision::Permanent,
                "code {code}"
            );
        }
    }

    #[test]
    fn classify_status_permanent_other_5xx() {
        let h = make_headers(None);
        for code in [501u16, 505] {
            let s = reqwest::StatusCode::from_u16(code).unwrap();
            assert_eq!(
                classify_status(s, &h),
                RetryDecision::Permanent,
                "code {code}"
            );
        }
    }

    fn fast_policy(max_retries: u32) -> RetryConfig {
        // Tighter delays so tests don't take forever; same algorithm.
        RetryConfig {
            max_retries,
            initial_delay: Duration::from_millis(20),
            backoff_factor: 2.0,
            max_delay: Duration::from_millis(200),
            busy_max_wait: if max_retries == 0 {
                Duration::ZERO
            } else {
                Duration::from_millis(350)
            },
            busy_initial_delay: Duration::from_millis(20),
            busy_max_delay: Duration::from_millis(80),
            busy_retry_after_cap: Duration::from_millis(200),
        }
    }

    fn build_test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test client")
    }

    #[tokio::test]
    async fn send_with_retry_does_not_retry_timeouts() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        // Server holds the response far longer than the client's total
        // timeout, forcing a reqwest timeout error on the first attempt.
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(3_000)))
            .mount(&server)
            .await;

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(1))
            .build()
            .expect("test client");
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(3);

        let err = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect_err("must time out");
        assert!(err.is_timeout(), "expected a timeout error, got: {err}");
        // A timed-out completion must NOT be retried: the model is still
        // generating server-side, and a retry would restart another
        // full-length generation while waiting out the whole timeout again.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn send_with_retry_succeeds_first_try() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(3);

        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok");
        assert_eq!(resp.status(), 200);
    }

    #[tokio::test]
    async fn send_with_retry_retries_on_503_then_succeeds() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(3);

        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok");
        assert_eq!(resp.status(), 200);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn send_with_retry_gives_up_after_max_attempts() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(3);

        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok (final response is the 500)");
        assert_eq!(resp.status(), 500);
        // Initial + 3 retries = 4 requests.
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn send_with_retry_does_not_retry_400() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;

        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(3);

        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok");
        assert_eq!(resp.status(), 400);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn send_with_retry_does_not_retry_when_disabled() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(0); // disabled

        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok");
        assert_eq!(resp.status(), 503);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn send_with_retry_honors_retry_after_header() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "1"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        // Use a policy whose busy_retry_after_cap and busy_max_wait exceed 1 s.
        let policy = RetryConfig {
            max_retries: 3,
            initial_delay: Duration::from_millis(20),
            backoff_factor: 2.0,
            max_delay: Duration::from_secs(5),
            busy_max_wait: Duration::from_secs(5),
            busy_initial_delay: Duration::from_millis(20),
            busy_max_delay: Duration::from_secs(5),
            busy_retry_after_cap: Duration::from_secs(5),
        };

        let start = std::time::Instant::now();
        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok");
        let elapsed = start.elapsed();
        assert_eq!(resp.status(), 200);
        assert!(
            elapsed >= Duration::from_millis(900),
            "expected ≥ ~1 s wait honoring Retry-After: 1, got {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn send_with_retry_caps_retry_after_at_max_delay() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "9999"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        // policy.max_delay == 200 ms; the 9999s Retry-After must be capped.
        let client = build_test_client();
        let url = format!("{}/v1/chat", server.uri());
        let policy = fast_policy(3);

        let start = std::time::Instant::now();
        let resp = send_with_retry(&policy, || client.post(&url).body("hi"))
            .await
            .expect("ok");
        let elapsed = start.elapsed();
        assert_eq!(resp.status(), 200);
        assert!(
            elapsed <= Duration::from_secs(2),
            "should cap Retry-After at policy.max_delay; got {elapsed:?}"
        );
    }
}
