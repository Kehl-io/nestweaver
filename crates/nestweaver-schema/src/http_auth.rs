//! Shared parsing of the HTTP `Authorization` header.

/// Extract the token from an `Authorization: Bearer <token>` header value.
///
/// RFC 9110 §11.1 makes the auth-scheme case-insensitive, so `bearer` and
/// `BEARER` are accepted as well as `Bearer` (a strict `strip_prefix("Bearer ")`
/// rejected conforming clients with a 401). One or more spaces may separate the
/// scheme from the token. Returns `None` for any other scheme, a missing
/// separator, or an empty token. The token itself is returned verbatim (no
/// trailing trim) so it still compares byte-for-byte against the configured
/// secret.
pub fn bearer_token(value: &str) -> Option<&str> {
    let (scheme, rest) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim_start_matches(' ');
    (!token.is_empty()).then_some(token)
}

/// Failed-authentication attempts allowed per peer key per minute on every
/// server listener (`/mcp`, `/admin/api`, `/metrics` and gRPC), counted against
/// one shared budget (nw-1107, nw-oy9s). A legitimate client behind the same
/// address keeps headroom for a mistyped token or two.
pub const AUTH_FAILURE_LIMIT_PER_MIN: u64 = 30;

/// Upper bound on the peer keys the failed-authentication limiter tracks, so
/// an address-rotating sender cannot grow it without bound (nw-oy9s).
pub const AUTH_FAILURE_MAX_KEYS: usize = 4096;

/// The key for a request with no peer address (unit tests and embedders that
/// supply none). Every such request shares one bucket.
pub const ANONYMOUS_PEER_KEY: &str = "anonymous-stateless";

/// Seconds a refused new key should wait when the limiter's map is full: one
/// whole refill window, after which idle buckets can be evicted.
const FULL_MAP_RETRY_AFTER_SECS: u64 = 60;

/// The rate-limit key for a peer address.
///
/// IPv4-mapped IPv6 addresses are canonicalised to IPv4, and an IPv6 address
/// is folded to its /64, so a sender cannot mint a fresh budget by rotating
/// addresses inside the prefix it controls (nw-1007, nw-oy9s).
pub fn auth_peer_key(ip: std::net::IpAddr) -> String {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => format!("ip:{ip}"),
        std::net::IpAddr::V6(ip) => {
            let network = std::net::Ipv6Addr::from(u128::from(ip) & (u128::MAX << 64));
            format!("ip:{network}/64")
        }
    }
}

struct AuthTokenBucket {
    tokens: f64,
    last_refill: std::time::Instant,
}

/// Bounded, per-key token-bucket rate limiter.
///
/// Used for the public device-flow endpoints and, as one shared instance, for
/// failed authentication on every server listener. It caps the number of
/// tracked keys so a flood of distinct source addresses cannot turn the
/// limiter itself into an unbounded-growth leak: when the map is full, idle
/// (fully refilled) buckets are evicted, and a new key is refused if the map
/// is still full.
///
/// Pure and synchronous so the refill and eviction logic is unit-testable
/// with an injectable clock.
pub struct AuthRateLimiter {
    buckets: std::sync::Mutex<std::collections::HashMap<String, AuthTokenBucket>>,
    capacity: f64,
    refill_per_sec: f64,
    max_keys: usize,
    clock: std::sync::Arc<dyn Fn() -> std::time::Instant + Send + Sync>,
}

impl AuthRateLimiter {
    pub fn new(requests_per_min: u64, max_keys: usize) -> Self {
        Self::new_with_clock(
            requests_per_min,
            max_keys,
            std::sync::Arc::new(std::time::Instant::now),
        )
    }

    /// The server's shared failed-authentication limiter:
    /// [`AUTH_FAILURE_LIMIT_PER_MIN`] per peer key, at most
    /// [`AUTH_FAILURE_MAX_KEYS`] keys.
    pub fn for_auth_failures() -> Self {
        Self::new(AUTH_FAILURE_LIMIT_PER_MIN, AUTH_FAILURE_MAX_KEYS)
    }

    pub fn new_with_clock(
        requests_per_min: u64,
        max_keys: usize,
        clock: std::sync::Arc<dyn Fn() -> std::time::Instant + Send + Sync>,
    ) -> Self {
        Self {
            buckets: std::sync::Mutex::new(std::collections::HashMap::new()),
            capacity: requests_per_min as f64,
            refill_per_sec: requests_per_min as f64 / 60.0,
            max_keys,
            clock,
        }
    }

    /// Consume one token for `key`. Returns `true` if the request is allowed.
    pub fn check(&self, key: &str) -> bool {
        self.try_acquire(key).is_ok()
    }

    /// Consume one token for `key`. On refusal returns the whole seconds (at
    /// least 1) the caller should wait, for a `Retry-After` hint.
    ///
    /// When the tracked-key cap is reached and `key` is new, fully refilled
    /// (idle) buckets are evicted first; if the map is still full the request
    /// is refused rather than inserting an unbounded new key.
    pub fn try_acquire(&self, key: &str) -> Result<(), u64> {
        let now = (self.clock)();
        // A panic while another thread held the lock leaves only token counts
        // behind, which are safe to keep using.
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if buckets.len() >= self.max_keys && !buckets.contains_key(key) {
            // Drop buckets that have fully refilled: they carry no state worth
            // keeping, and freeing them keeps the map bounded.
            let cap = self.capacity;
            let refill = self.refill_per_sec;
            buckets.retain(|_, b| {
                let elapsed = now.duration_since(b.last_refill).as_secs_f64();
                (b.tokens + elapsed * refill) < cap
            });
            if buckets.len() >= self.max_keys {
                return Err(FULL_MAP_RETRY_AFTER_SECS);
            }
        }

        let bucket = buckets
            .entry(key.to_string())
            .or_insert_with(|| AuthTokenBucket {
                tokens: self.capacity,
                last_refill: now,
            });
        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        bucket.last_refill = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else if self.refill_per_sec > 0.0 {
            let wait = (1.0 - bucket.tokens) / self.refill_per_sec;
            Err((wait.ceil() as u64).max(1))
        } else {
            Err(FULL_MAP_RETRY_AFTER_SECS)
        }
    }

    /// Count one failed authentication from `peer`. Returns the `Retry-After`
    /// seconds when the peer key has exhausted its budget (or the map is full
    /// and the key is new), and `None` when the failure is still within
    /// budget and the caller should answer with its ordinary 401.
    pub fn record_failure(&self, peer: Option<std::net::IpAddr>) -> Option<u64> {
        let key = peer.map_or_else(|| ANONYMOUS_PEER_KEY.to_string(), auth_peer_key);
        self.try_acquire(&key).err()
    }

    /// The number of keys currently tracked.
    pub fn tracked_keys(&self) -> usize {
        self.buckets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::bearer_token;
    use super::{AuthRateLimiter, auth_peer_key};
    use std::net::IpAddr;

    #[test]
    fn auth_peer_key_folds_ipv6_to_its_64_and_canonicalises_mapped_ipv4() {
        let key = |s: &str| auth_peer_key(s.parse::<IpAddr>().unwrap());
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        assert_eq!(key("::ffff:127.0.0.2"), key("127.0.0.2"));
    }

    /// nw-oy9s: two addresses in one /64 share one failure budget, so the
    /// 31st failure from the second address is refused.
    #[test]
    fn auth_failures_share_a_budget_across_one_ipv6_64() {
        let limiter = AuthRateLimiter::for_auth_failures();
        let first: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let second: IpAddr = "2001:db8:1:2::2".parse().unwrap();
        for _ in 0..super::AUTH_FAILURE_LIMIT_PER_MIN {
            assert_eq!(limiter.record_failure(Some(first)), None);
        }
        assert!(limiter.record_failure(Some(second)).is_some_and(|s| s >= 1));
        assert_eq!(limiter.tracked_keys(), 1);
    }

    #[test]
    fn auth_failures_share_a_budget_across_mapped_and_plain_ipv4() {
        let limiter = AuthRateLimiter::for_auth_failures();
        let mapped: IpAddr = "::ffff:127.0.0.2".parse().unwrap();
        let plain: IpAddr = "127.0.0.2".parse().unwrap();
        for _ in 0..super::AUTH_FAILURE_LIMIT_PER_MIN {
            assert_eq!(limiter.record_failure(Some(mapped)), None);
        }
        assert!(limiter.record_failure(Some(plain)).is_some());
    }

    #[test]
    fn a_full_auth_failure_map_refuses_a_new_key_and_stays_bounded() {
        let limiter = AuthRateLimiter::new(30, 2);
        for ip in ["10.0.0.1", "10.0.0.2"] {
            assert_eq!(limiter.record_failure(Some(ip.parse().unwrap())), None);
        }
        assert_eq!(
            limiter.record_failure(Some("10.0.0.3".parse().unwrap())),
            Some(60)
        );
        assert_eq!(limiter.tracked_keys(), 2);
    }

    #[test]
    fn scheme_is_case_insensitive() {
        for scheme in ["Bearer", "bearer", "BEARER", "bEaReR"] {
            assert_eq!(bearer_token(&format!("{scheme} tok-123")), Some("tok-123"));
        }
    }

    #[test]
    fn tolerates_extra_spaces_between_scheme_and_token() {
        assert_eq!(bearer_token("Bearer    tok"), Some("tok"));
    }

    #[test]
    fn token_is_returned_verbatim() {
        assert_eq!(bearer_token("Bearer a b"), Some("a b"));
        assert_eq!(bearer_token("Bearer tok "), Some("tok "));
    }

    #[test]
    fn rejects_other_schemes_and_malformed_values() {
        for value in [
            "",
            "Bearer",
            "Bearer ",
            "Bearer   ",
            "Basic dXNlcjpwdw==",
            "Bearertok",
            "Token Bearer x",
            " Bearer tok",
        ] {
            assert_eq!(bearer_token(value), None, "{value:?}");
        }
    }
}
