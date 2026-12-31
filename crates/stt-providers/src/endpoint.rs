//! Endpoint resolution and URL caching for remote STT providers.

use std::time::{Duration, Instant};

use medical_core::error::{AppError, AppResult, ServiceKind};
use medical_core::types::{RemoteEndpoint, endpoint_url};

const CACHE_TTL: Duration = Duration::from_secs(30);

/// Cached result of endpoint resolution.
///
/// Stored inside `RemoteSttProvider` behind a `Mutex`. The cache is invalidated
/// when `set_endpoint()` is called or when `resolved_at` exceeds `CACHE_TTL`.
pub struct ResolvedCache {
    /// The resolved base URL (e.g. `http://192.168.1.42:8080`).
    pub url: String,
    /// When this URL was resolved. Compared against `CACHE_TTL` (30 seconds).
    pub resolved_at: Instant,
}

impl ResolvedCache {
    /// Returns true while this cached resolution is still within `CACHE_TTL`.
    pub fn is_fresh(&self) -> bool {
        self.resolved_at.elapsed() < CACHE_TTL
    }
}

/// Resolve the current base URL from a RemoteEndpoint or fall back to static base_url.
///
/// If an endpoint is configured, probes LAN then Tailscale addresses with a 30-second
/// cache. Returns the first reachable address or an EndpointOffline error if both fail.
pub async fn current_base_url(
    endpoint: &Option<RemoteEndpoint>,
    base_url: &str,
    cache: &mut Option<ResolvedCache>,
) -> AppResult<String> {
    if let Some(ep) = endpoint {
        // Check cache validity
        if let Some(c) = cache.as_ref()
            && c.resolved_at.elapsed() < CACHE_TTL
        {
            return Ok(c.url.clone());
        }

        // Resolve endpoint (probe LAN then Tailscale). The resolver now
        // classifies WHY the probe failed (refused / DNS / timeout) —
        // mirror of preflight::classify_reqwest_error on the HTTP side —
        // so the offline dialog shows the correct message instead of
        // claiming every failure was a timeout.
        let url = match ep.resolve_base_url().await {
            Ok(url) => url,
            Err(probe) => {
                // Prefer the host the failing probe actually targeted;
                // fall back to LAN → Tailscale → "(unresolved)".
                let use_tls = ep.use_tls();
                let endpoint = probe
                    .host
                    .as_deref()
                    .map(|h| endpoint_url(h, ep.port, use_tls))
                    .or_else(|| {
                        ep.lan
                            .as_deref()
                            .map(|h| endpoint_url(h, ep.port, use_tls))
                            .or_else(|| {
                                ep.tailscale
                                    .as_deref()
                                    .map(|h| endpoint_url(h, ep.port, use_tls))
                            })
                    })
                    .unwrap_or_else(|| "(unresolved)".into());

                return Err(AppError::EndpointOffline {
                    service: ServiceKind::RemoteStt,
                    endpoint,
                    reason: probe.reason,
                    provider_name: "Whisper STT".into(),
                });
            }
        };

        // Update cache
        *cache = Some(ResolvedCache {
            url: url.clone(),
            resolved_at: Instant::now(),
        });

        return Ok(url);
    }

    Ok(base_url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn returns_cached_url_within_ttl() {
        let mut cache = Some(ResolvedCache {
            url: "http://cached.example.com:8080".to_string(),
            resolved_at: Instant::now(),
        });

        // Even with an endpoint configured, should return cached URL
        let endpoint = Some(RemoteEndpoint {
            lan: Some("lan.example.com".to_string()),
            tailscale: None,
            port: 8080,
            bearer: None,
            tls_fingerprint: None,
        });

        let result = current_base_url(&endpoint, "http://fallback.com:8080", &mut cache).await;
        assert_eq!(result.unwrap(), "http://cached.example.com:8080");
    }

    #[tokio::test]
    async fn resolves_fresh_url_when_cache_expired() {
        use std::net::TcpListener;

        // Bind a local port so the probe succeeds
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let endpoint = Some(RemoteEndpoint {
            lan: Some("127.0.0.1".to_string()),
            tailscale: None,
            port,
            bearer: None,
            tls_fingerprint: None,
        });

        // Pre-populate cache with expired entry pointing to different URL
        let mut cache = Some(ResolvedCache {
            url: "http://old.example.com:8080".to_string(),
            resolved_at: Instant::now() - Duration::from_secs(31), // Expired
        });

        // Should ignore expired cache and resolve fresh
        let result = current_base_url(&endpoint, "http://fallback.com:8080", &mut cache)
            .await
            .unwrap();
        assert_eq!(
            result,
            format!("http://127.0.0.1:{}", port),
            "should resolve fresh, not use expired cache"
        );

        // Cache should be updated with new URL
        let updated = cache.unwrap();
        assert_eq!(updated.url, result);
        assert!(
            updated.resolved_at.elapsed() < Duration::from_secs(1),
            "cache timestamp should be fresh"
        );
    }

    #[tokio::test]
    async fn current_base_url_returns_static_when_no_endpoint() {
        let mut cache = None;
        let result = current_base_url(&None, "http://localhost:8080", &mut cache).await;
        assert_eq!(result.unwrap(), "http://localhost:8080");
    }

    #[tokio::test]
    async fn current_base_url_caches_for_30s() {
        use std::net::TcpListener;

        // Bind a local port so the probe succeeds
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let endpoint = Some(RemoteEndpoint {
            lan: Some("127.0.0.1".to_string()),
            tailscale: None,
            port,
            bearer: None,
            tls_fingerprint: None,
        });

        let mut cache = None;

        // First call resolves and caches
        let url1 = current_base_url(&endpoint, "http://fallback.com:8080", &mut cache)
            .await
            .unwrap();
        assert_eq!(url1, format!("http://127.0.0.1:{}", port));
        assert!(cache.is_some());

        // Drop the listener (close the port)
        drop(listener);

        // Second call should return cached URL (port is closed, so fresh probe would fail)
        let url2 = current_base_url(&endpoint, "http://fallback.com:8080", &mut cache)
            .await
            .unwrap();
        assert_eq!(url1, url2, "cache should serve URL even after port closes");
    }

    /// B6: `current_base_url` must preserve the probe's classified
    /// `OfflineReason` (refused / DNS failure / genuine timeout) into the
    /// `EndpointOffline` error instead of flattening everything to
    /// `Timeout`. The offline dialog renders a distinct sentence per reason.
    mod offline_reasons {
        use super::*;
        use medical_core::error::OfflineReason;

        fn dead_port() -> u16 {
            // Bind then immediately drop: a free port that is guaranteed
            // closed — connects are actively refused.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            drop(listener);
            port
        }

        fn expect_offline(result: AppResult<String>) -> (String, OfflineReason) {
            match result {
                Err(AppError::EndpointOffline {
                    endpoint, reason, ..
                }) => (endpoint, reason),
                other => panic!("expected EndpointOffline, got {other:?}"),
            }
        }

        #[tokio::test]
        async fn refused_connection_is_reported_as_refused() {
            let port = dead_port();
            let endpoint = Some(RemoteEndpoint {
                lan: Some("127.0.0.1".to_string()),
                tailscale: None,
                port,
                bearer: None,
                tls_fingerprint: None,
            });
            let mut cache = None;
            let (endpoint_str, reason) = expect_offline(
                current_base_url(&endpoint, "http://fallback:8080", &mut cache).await,
            );
            assert_eq!(reason, OfflineReason::ConnectionRefused);
            assert_eq!(endpoint_str, format!("http://127.0.0.1:{port}"));
        }

        #[tokio::test]
        async fn unresolvable_host_is_reported_as_dns_failure() {
            // `.invalid` is reserved by RFC 2606 to always fail DNS.
            let endpoint = Some(RemoteEndpoint {
                lan: Some("stt-host.invalid".to_string()),
                tailscale: None,
                port: 8080,
                bearer: None,
                tls_fingerprint: None,
            });
            let mut cache = None;
            let (endpoint_str, reason) = expect_offline(
                current_base_url(&endpoint, "http://fallback:8080", &mut cache).await,
            );
            assert_eq!(reason, OfflineReason::DnsFailure);
            assert_eq!(endpoint_str, "http://stt-host.invalid:8080");
        }

        #[tokio::test]
        async fn silent_host_is_reported_as_timeout() {
            // TEST-NET-1 never answers; the probe deadline must elapse.
            let endpoint = Some(RemoteEndpoint {
                lan: Some("192.0.2.1".to_string()),
                tailscale: None,
                port: 19999,
                bearer: None,
                tls_fingerprint: None,
            });
            let mut cache = None;
            let (_, reason) = expect_offline(
                current_base_url(&endpoint, "http://fallback:8080", &mut cache).await,
            );
            assert_eq!(reason, OfflineReason::Timeout);
        }
    }
}
