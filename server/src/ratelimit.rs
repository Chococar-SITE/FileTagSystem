//! In-memory limiters (§7.4): a token bucket for the general API throttle, a
//! failure counter with lockout for logins / 2FA, and a count of what goes on
//! at the same time. Single-instance only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Who a rate limit applies to: an IPv4 address, or an IPv6 /64 — one
/// subscriber usually holds a whole /64 and could otherwise hop addresses.
pub fn limit_key(ip: &str) -> String {
    match ip.parse::<std::net::Ipv6Addr>() {
        Ok(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        Err(_) => ip.to_string(),
    }
}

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
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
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

/// Failures in the current window, window start, locked-until, and what was at
/// stake (see [`Lockout::fail`]).
type LockState = (u32, Instant, Option<Instant>, String);

/// What became of a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Counted,
    /// Counted, and the one that locks the key.
    Locks,
    /// Not counted: others had locked the key by then. Whoever tried is not
    /// to learn that it failed.
    Late,
}

/// Failure counter that locks a key for `lockout` after `max` failures
/// (0 = never).
pub struct Lockout {
    inner: Mutex<HashMap<String, LockState>>,
    max: u32,
    lockout: Duration,
}

impl Lockout {
    /// Locks a key for `lockout` once it reaches `max` failures within one
    /// `lockout`-long window; older failures are forgotten.
    pub fn new(max: u32, lockout: Duration) -> Self {
        Lockout {
            inner: Mutex::new(HashMap::new()),
            max,
            lockout,
        }
    }

    pub fn allowed(&self, key: &str) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        match g.get(key) {
            Some((_, _, Some(until), _)) if now < *until => false,
            Some((_, _, Some(_), _)) => {
                g.remove(key);
                true
            }
            _ => true,
        }
    }

    /// Counts a failure, unless `key` is locked: one step, so that no more
    /// than `max` are counted however many fail at the same moment. `about`:
    /// the secret they were to find out, or something that changes with it.
    pub fn fail(&self, key: &str, about: &str) -> Failure {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        // Keep the map bounded: drop idle, unlocked entries.
        if g.len() > 10_000 {
            let window = self.lockout;
            g.retain(|_, (_, start, until, _)| {
                until.is_some_and(|u| u > now) || now.duration_since(*start) < window
            });
        }
        let new = || (0, now, None, about.to_string());
        let e = g.entry(key.to_string()).or_insert_with(new);
        match e.2 {
            Some(until) if now < until => return Failure::Late,
            None if now.duration_since(e.1) <= self.lockout => {}
            _ => *e = new(),
        }
        e.0 += 1;
        if self.max > 0 && e.0 >= self.max {
            e.2 = Some(now + self.lockout);
            return Failure::Locks;
        }
        Failure::Counted
    }

    /// Forgets the failures of `key` after a success; false if it is locked,
    /// and stays so.
    pub fn pass(&self, key: &str) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let locked = |s: &LockState| s.2.is_some_and(|until| now < until);
        if g.get(key).is_some_and(locked) {
            return false;
        }
        g.remove(key);
        true
    }

    /// Forgets the failures of `key`, and unlocks it, if they were about another
    /// secret than `about`, the present one: they say nothing about this one.
    pub fn renew(&self, key: &str, about: &str) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if g.get(key).is_some_and(|(.., was)| was != about) {
            g.remove(key);
        }
    }

    pub fn reset(&self, key: &str) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
    }

    /// [`reset`](Self::reset) for all keys that start with `prefix`.
    pub fn reset_all(&self, prefix: &str) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|k, _| !k.starts_with(prefix));
    }
}

/// Lets each key have up to `max` places at the same time.
pub struct AtOnce {
    taken: Taken,
    max: usize,
}

type Taken = Arc<Mutex<HashMap<String, usize>>>;

/// Free again when dropped.
pub struct Place {
    taken: Taken,
    key: String,
}

impl AtOnce {
    pub fn new(max: usize) -> Self {
        AtOnce {
            taken: Taken::default(),
            max,
        }
    }

    pub fn enter(&self, key: &str) -> Option<Place> {
        let mut g = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        let n = g.get(key).copied().unwrap_or(0);
        if n >= self.max {
            return None;
        }
        g.insert(key.to_string(), n + 1);
        Some(Place {
            taken: self.taken.clone(),
            key: key.to_string(),
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut g = self.taken.lock().unwrap_or_else(PoisonError::into_inner);
        match g.get_mut(&self.key) {
            Some(n) if *n > 1 => *n -= 1,
            _ => drop(g.remove(&self.key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_counted_per_key() {
        let l = AtOnce::new(2);
        let (one, two) = (l.enter("a"), l.enter("a"));
        assert!(one.is_some() && two.is_some());
        assert!(l.enter("a").is_none());
        assert!(l.enter("b").is_some(), "keys are independent");
        drop(one);
        let again = l.enter("a");
        assert!(again.is_some() && l.enter("a").is_none());
        drop((two, again));
        assert!(l.taken.lock().unwrap().is_empty(), "nothing is left behind");
    }

    #[test]
    fn ipv6_is_limited_per_subnet() {
        assert_eq!(
            limit_key("2001:db8:1:2::1"),
            limit_key("2001:db8:1:2:ffff::9")
        );
        assert_ne!(limit_key("2001:db8:1:2::1"), limit_key("2001:db8:1:3::1"));
        assert_eq!(limit_key("10.0.0.1"), "10.0.0.1");
    }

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
    fn failures_expire_after_the_window() {
        let l = Lockout::new(2, Duration::from_millis(30));
        l.fail("k", "");
        std::thread::sleep(Duration::from_millis(40));
        l.fail("k", ""); // first failure is outside the window
        assert!(l.allowed("k"));
    }

    #[test]
    fn lockout_after_max() {
        let l = Lockout::new(2, Duration::from_secs(60));
        assert!(l.allowed("u"));
        assert_eq!(l.fail("u", ""), Failure::Counted);
        assert!(l.allowed("u"));
        assert_eq!(l.fail("u", ""), Failure::Locks);
        assert!(!l.allowed("u"));
        assert_eq!(l.fail("u", ""), Failure::Late);
        assert!(!l.pass("u"), "a success that comes too late");
        assert!(!l.allowed("u"));
        l.reset("u");
        assert!(l.allowed("u"));
        l.fail("v", "");
        assert!(l.pass("v"));
        l.fail("v", "");
        assert!(l.allowed("v"), "counted anew after a success");
        l.fail("v", "");
        l.reset_all("u");
        assert!(!l.allowed("v"));
        l.reset_all("v");
        assert!(l.allowed("v"));
        l.fail("w", "old");
        l.fail("w", "old");
        l.renew("w", "old");
        assert!(!l.allowed("w"));
        l.renew("w", "new");
        assert!(l.allowed("w"));
        l.fail("w", "new");
        l.renew("w", "newer");
        assert_eq!(l.fail("w", "newer"), Failure::Counted, "counted anew");
        l.renew("w", "newer");
        assert_eq!(l.fail("w", "newer"), Failure::Locks);
    }
}
