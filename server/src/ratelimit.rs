//! In-memory limiters (§7.4): a token bucket for the general API throttle and
//! a failure counter with lockout for logins / 2FA. Single-instance only.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Token bucket keyed by client (e.g. IP).
pub struct TokenBucket {
    inner: Mutex<(HashMap<String, Bucket>, Instant)>,
    rate: f64,
    burst: f64,
}

impl TokenBucket {
    pub fn new(rate: f64, burst: f64) -> Self {
        TokenBucket {
            inner: Mutex::new((HashMap::new(), Instant::now())),
            rate: if rate > 0.0 { rate } else { 1.0 },
            burst: burst.max(1.0),
        }
    }

    pub fn allow(&self, key: &str) -> bool {
        self.allow_at(key, Instant::now())
    }

    fn allow_at(&self, key: &str, now: Instant) -> bool {
        let mut g = self.inner.lock().expect("limiter poisoned");
        let (buckets, last_sweep) = &mut *g;
        // Drop idle buckets at most once a minute so unique keys can't grow the map unbounded.
        if now.duration_since(*last_sweep) >= Duration::from_secs(60) {
            *last_sweep = now;
            buckets.retain(|_, b| now.duration_since(b.last) <= Duration::from_secs(600));
        }
        let b = buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: self.burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        if elapsed > 0.0 {
            b.tokens = (b.tokens + elapsed * self.rate).min(self.burst);
            b.last = now;
        }
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Failure counter that locks a key for `lockout` after `max` failures.
pub struct Lockout {
    inner: Mutex<HashMap<String, (u32, Option<Instant>)>>,
    max: u32,
    lockout: Duration,
}

impl Lockout {
    pub fn new(max: u32, lockout: Duration) -> Self {
        Lockout {
            inner: Mutex::new(HashMap::new()),
            max,
            lockout,
        }
    }

    pub fn allowed(&self, key: &str) -> bool {
        let mut g = self.inner.lock().expect("lockout poisoned");
        match g.get(key) {
            Some((_, Some(until))) if Instant::now() < *until => false,
            Some((_, Some(_))) => {
                g.remove(key);
                true
            }
            _ => true,
        }
    }

    pub fn fail(&self, key: &str) {
        let mut g = self.inner.lock().expect("lockout poisoned");
        let e = g.entry(key.to_string()).or_insert((0, None));
        e.0 += 1;
        if self.max > 0 && e.0 >= self.max {
            e.1 = Some(Instant::now() + self.lockout);
        }
    }

    pub fn reset(&self, key: &str) {
        self.inner.lock().expect("lockout poisoned").remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_refills() {
        let l = TokenBucket::new(1.0, 2.0);
        let t0 = Instant::now();
        assert!(l.allow_at("a", t0));
        assert!(l.allow_at("a", t0));
        assert!(!l.allow_at("a", t0));
        assert!(l.allow_at("b", t0), "keys are independent");
        assert!(l.allow_at("a", t0 + Duration::from_millis(1100)));
    }

    #[test]
    fn lockout_after_max() {
        let l = Lockout::new(2, Duration::from_secs(60));
        assert!(l.allowed("u"));
        l.fail("u");
        assert!(l.allowed("u"));
        l.fail("u");
        assert!(!l.allowed("u"));
        l.reset("u");
        assert!(l.allowed("u"));
    }
}
