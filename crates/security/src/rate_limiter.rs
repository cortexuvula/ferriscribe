//! Token-bucket rate limiter.
//!
//! A simple in-process rate limiter suitable for guarding per-provider
//! API call rates, local-AI request bursts, or any "N requests per
//! minute" budget. Not thread-safe on its own — wrap in a `Mutex` if
//! you need to share it across async tasks.
//!
//! Tokens are refilled continuously (not in discrete per-minute windows)
//! so the limiter behaves like a smooth leaky bucket rather than a
//! fixed-window counter: a burst of `capacity` requests is allowed
//! immediately after a long idle period, then subsequent requests are
//! throttled until tokens accumulate.

use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// A token-bucket rate limiter.
///
/// Constructed with a per-minute capacity; refills continuously at
/// `capacity / 60` tokens per second. `try_acquire` consumes one token
/// and returns `true` on success, `false` when the bucket is empty.
///
/// # Thread safety
///
/// `RateLimiter` is `Send` but not `Sync` — it holds an `Instant` and a
/// `f64` token count with interior mutation on `try_acquire`. Wrap in a
/// `Mutex` to share across tasks.
pub struct RateLimiter {
    capacity: u32,
    tokens: f64,
    refill_rate: f64, // tokens per second
    last_refill: Instant,
}

impl RateLimiter {
    /// Create a limiter that allows `requests_per_minute` requests per
    /// minute.
    ///
    /// The bucket starts full — the first `requests_per_minute` calls to
    /// [`RateLimiter::try_acquire`] will succeed immediately before
    /// throttling kicks in.
    pub fn new(requests_per_minute: u32) -> Self {
        Self {
            capacity: requests_per_minute,
            tokens: requests_per_minute as f64,
            refill_rate: requests_per_minute as f64 / 60.0,
            last_refill: Instant::now(),
        }
    }

    /// Attempt to consume one token.
    ///
    /// Returns `true` if the request is allowed (bucket had at least one
    /// token), `false` if the bucket is empty and the caller should
    /// back off. Each call also advances the internal refill clock so
    /// tokens accumulated since the last call are credited.
    pub fn try_acquire(&mut self) -> bool {
        self.refill();
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Check whether the bucket is currently empty without consuming a token.
    pub fn is_exhausted(&mut self) -> bool {
        self.refill();
        self.tokens < 1.0
    }

    /// Add tokens proportional to elapsed time since the last refill.
    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_rate).min(self.capacity as f64);
        self.last_refill = now;
    }
}

/// Pre-validation admission guard for bearer-authenticated endpoints.
///
/// Bounds uncached token validation work when an attacker exhausts the
/// failed-auth budget:
/// - Known previously-validated bearer hashes bypass the pre-check (and still
///   undergo live `TokenStore::validate` so revocations take effect immediately).
/// - Uncached bearers are rejected with 429 *before* touching `TokenStore`
///   once the failure bucket is exhausted.
/// - Sampled throttle counters prevent log flooding under brute-force bursts.
pub struct AuthAdmissionGuard {
    fail_limiter: Mutex<RateLimiter>,
    known_valid_hashes: Mutex<HashSet<[u8; 32]>>,
    throttled_total: AtomicU64,
}

impl AuthAdmissionGuard {
    const MAX_KNOWN_VALID: usize = 256;

    pub fn new(failures_per_minute: u32) -> Self {
        Self {
            fail_limiter: Mutex::new(RateLimiter::new(failures_per_minute)),
            known_valid_hashes: Mutex::new(HashSet::new()),
            throttled_total: AtomicU64::new(0),
        }
    }

    fn token_hash(token: &str) -> [u8; 32] {
        let digest = Sha256::digest(token.as_bytes());
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest[..]);
        out
    }

    /// Check whether an incoming bearer token should be admitted to
    /// `TokenStore::validate`. Returns `false` (caller should return 429
    /// immediately without hitting the DB) when the failure budget is
    /// exhausted and the token is not a previously-validated client.
    pub fn admit_before_validate(&self, token: &str) -> bool {
        let hash = Self::token_hash(token);
        if let Ok(known) = self.known_valid_hashes.lock()
            && known.contains(&hash)
        {
            return true;
        }
        let exhausted = self
            .fail_limiter
            .lock()
            .map(|mut l| l.is_exhausted())
            .unwrap_or(false);
        !exhausted
    }

    /// Record a successful token validation so this client keeps its fast
    /// admission path even if an unauthenticated peer exhausts the failure
    /// bucket.
    pub fn record_valid(&self, token: &str) {
        let hash = Self::token_hash(token);
        if let Ok(mut known) = self.known_valid_hashes.lock() {
            if known.len() >= Self::MAX_KNOWN_VALID && !known.contains(&hash) {
                known.clear();
            }
            known.insert(hash);
        }
    }

    /// Record a failed/missing/revoked authentication attempt. Evicts the
    /// token hash (if any) from the known-valid set and consumes one token
    /// from the failure bucket. Returns `true` if the caller is now throttled
    /// (should return 429).
    pub fn record_failure(&self, token: Option<&str>) -> bool {
        if let Some(tok) = token {
            let hash = Self::token_hash(tok);
            if let Ok(mut known) = self.known_valid_hashes.lock() {
                known.remove(&hash);
            }
        }
        self.fail_limiter
            .lock()
            .map(|mut l| !l.try_acquire())
            .unwrap_or(false)
    }

    /// Increment the throttled-request counter and return `Some(total)` on
    /// sampled milestones (1, 10, 100, 200, ...) to avoid log flooding.
    pub fn note_throttled(&self) -> Option<u64> {
        let n = self.throttled_total.fetch_add(1, Ordering::Relaxed) + 1;
        if n == 1 || n == 10 || n.is_multiple_of(100) {
            Some(n)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_within_capacity() {
        let mut rl = RateLimiter::new(5);
        for _ in 0..5 {
            assert!(rl.try_acquire(), "should be allowed within capacity");
        }
    }

    #[test]
    fn blocks_when_exhausted() {
        let mut rl = RateLimiter::new(3);
        // Drain all tokens
        assert!(rl.try_acquire());
        assert!(rl.try_acquire());
        assert!(rl.try_acquire());
        // Next request must be blocked
        assert!(!rl.try_acquire(), "should be blocked when exhausted");
        assert!(rl.is_exhausted());
    }

    #[test]
    fn auth_admission_guard_blocks_uncached_before_validate_while_preserving_known_clients() {
        let guard = AuthAdmissionGuard::new(2);
        guard.record_valid("good-tok");
        assert!(guard.admit_before_validate("bad-1"));
        assert!(!guard.record_failure(Some("bad-1")));
        assert!(guard.admit_before_validate("bad-2"));
        assert!(!guard.record_failure(Some("bad-2")));
        // Bucket now exhausted: uncached bogus token is rejected BEFORE validation.
        assert!(!guard.admit_before_validate("bad-3"));
        // Known valid client still gets admitted for live revocation check.
        assert!(guard.admit_before_validate("good-tok"));
        // Once revoked/failed, it is evicted from known_valid_hashes.
        assert!(guard.record_failure(Some("good-tok")));
        assert!(!guard.admit_before_validate("good-tok"));
    }
}
