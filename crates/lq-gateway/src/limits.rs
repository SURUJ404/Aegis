//! Deterministic edge controls: per-client rate limiting and nonce replay
//! protection.
//!
//! Both use logical time supplied by the caller (`now_ms`), never a wall clock,
//! so the gateway's behaviour is testable and reproducible. State is kept in
//! `BTreeMap`s for stable iteration and snapshots.

use std::collections::BTreeMap;

/// Fixed-window request quota per client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitConfig {
    /// Maximum admitted commands per window. `0` disables the limiter.
    pub max_requests: u32,
    /// Window length in milliseconds.
    pub window_ms: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            max_requests: 100,
            window_ms: 1_000,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Window {
    start_ms: u64,
    count: u32,
}

/// Per-client fixed-window limiter.
#[derive(Debug, Clone, Default)]
pub struct RateLimiter {
    windows: BTreeMap<String, Window>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Count one request for `client` at `now_ms`. Returns `false` when the
    /// window quota is exhausted (the request is *not* counted).
    pub fn check(&mut self, client: &str, now_ms: u64, cfg: RateLimitConfig) -> bool {
        if cfg.max_requests == 0 || cfg.window_ms == 0 {
            return true;
        }
        let window = self.windows.entry(client.to_owned()).or_insert(Window {
            start_ms: now_ms,
            count: 0,
        });
        let elapsed = now_ms.saturating_sub(window.start_ms);
        if elapsed >= cfg.window_ms {
            window.start_ms = now_ms;
            window.count = 0;
        }
        if window.count >= cfg.max_requests {
            return false;
        }
        window.count += 1;
        true
    }

    pub fn remaining(&self, client: &str, now_ms: u64, cfg: RateLimitConfig) -> u32 {
        if cfg.max_requests == 0 {
            return u32::MAX;
        }
        let Some(window) = self.windows.get(client) else {
            return cfg.max_requests;
        };
        if now_ms.saturating_sub(window.start_ms) >= cfg.window_ms {
            cfg.max_requests
        } else {
            cfg.max_requests.saturating_sub(window.count)
        }
    }

    pub fn reset(&mut self, client: &str) {
        self.windows.remove(client);
    }
}

/// Monotonic per-client nonce tracking.
#[derive(Debug, Clone, Default)]
pub struct NonceTracker {
    last: BTreeMap<String, u64>,
}

impl NonceTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Admit `nonce` only when it is strictly greater than the last admitted
    /// nonce for `client`. A rejected (too-low) nonce does not advance state.
    pub fn accept(&mut self, client: &str, nonce: u64) -> bool {
        match self.last.get(client) {
            Some(last) if nonce <= *last => false,
            _ => {
                self.last.insert(client.to_owned(), nonce);
                true
            }
        }
    }

    pub fn last(&self, client: &str) -> Option<u64> {
        self.last.get(client).copied()
    }

    pub fn reset(&mut self, client: &str) {
        self.last.remove(client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_window_rolls_over() {
        let mut limiter = RateLimiter::new();
        let cfg = RateLimitConfig {
            max_requests: 2,
            window_ms: 100,
        };
        assert!(limiter.check("a", 0, cfg));
        assert!(limiter.check("a", 10, cfg));
        assert!(!limiter.check("a", 20, cfg));
        // Another client has its own window.
        assert!(limiter.check("b", 20, cfg));
        // New window at 100ms.
        assert!(limiter.check("a", 100, cfg));
        assert_eq!(limiter.remaining("a", 100, cfg), 1);
    }

    #[test]
    fn zero_quota_disables_rate_limiting() {
        let mut limiter = RateLimiter::new();
        let cfg = RateLimitConfig {
            max_requests: 0,
            window_ms: 10,
        };
        for _ in 0..10 {
            assert!(limiter.check("a", 0, cfg));
        }
    }

    #[test]
    fn nonce_must_increase() {
        let mut nonces = NonceTracker::new();
        assert!(nonces.accept("a", 1));
        assert!(!nonces.accept("a", 1));
        assert!(!nonces.accept("a", 0));
        assert!(nonces.accept("a", 2));
        assert_eq!(nonces.last("a"), Some(2));
    }
}
