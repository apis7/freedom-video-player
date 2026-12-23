//! In-memory sliding-window limiter (failed logins per IP and per username+IP,
//! sign-ups, captcha challenges and spent captchas per IP).
//!
//! Why memory and not a `login_attempts` table: the hub runs as one container,
//! the records only matter for 15–60 minutes, and keeping them out of the
//! database means IP addresses are never written to disk. A restart clears
//! the counters, which only ever helps a legitimate user.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct Limiter {
    max: usize,
    window: Duration,
    map: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Limiter {
    pub fn new(max: usize, window: Duration) -> Self {
        assert!(max > 0);
        Limiter { max, window, map: Mutex::new(HashMap::new()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, VecDeque<Instant>>> {
        self.map.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn drop_old(q: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while q.front().is_some_and(|t| now.saturating_duration_since(*t) >= window) {
            q.pop_front();
        }
    }

    /// `Err(retry_after)` if `key` has used up its allowance in the current window.
    pub fn check(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut m = self.lock();
        let Some(q) = m.get_mut(key) else { return Ok(()) };
        Self::drop_old(q, now, self.window);
        if q.len() >= self.max {
            let oldest = *q.front().expect("non-empty");
            return Err((oldest + self.window).saturating_duration_since(now).max(Duration::from_secs(1)));
        }
        Ok(())
    }

    /// Count one event (a failure, or a sign-up) for `key`.
    pub fn record(&self, key: &str, now: Instant) {
        let mut m = self.lock();
        let q = m.entry(key.to_string()).or_default();
        Self::drop_old(q, now, self.window);
        q.push_back(now);
        while q.len() > self.max {
            q.pop_front();
        }
    }

    pub fn clear(&self, key: &str) {
        self.lock().remove(key);
    }

    /// Check and count in one step, under one lock: `Ok` means an event was
    /// recorded at `now`. Concurrent callers can't all pass a check that
    /// would only be recorded after slow work (argon2) — the race that let
    /// 40 parallel wrong passwords through a limit of 5.
    pub fn try_acquire(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut m = self.lock();
        let q = m.entry(key.to_string()).or_default();
        Self::drop_old(q, now, self.window);
        if q.len() >= self.max {
            let oldest = *q.front().expect("non-empty");
            return Err((oldest + self.window).saturating_duration_since(now).max(Duration::from_secs(1)));
        }
        q.push_back(now);
        Ok(())
    }

    /// Give back one event recorded by `try_acquire` at `at`.
    pub fn release(&self, key: &str, at: Instant) {
        let mut m = self.lock();
        if let Some(q) = m.get_mut(key) {
            if let Some(i) = q.iter().rposition(|t| *t == at) {
                q.remove(i);
            }
            if q.is_empty() {
                m.remove(key);
            }
        }
    }

    /// Forget everything older than the window. Run periodically.
    pub fn prune(&self, now: Instant) {
        let window = self.window;
        self.lock().retain(|_, q| {
            Self::drop_old(q, now, window);
            !q.is_empty()
        });
    }

    #[cfg(test)]
    fn keys(&self) -> usize {
        self.lock().len()
    }
}

/// Failed password checks, counted two ways:
/// - per (client IP, username): the tight limit. Keyed on the pair so a
///   stranger's failures can't lock an account's owner out from their own network.
/// - per client IP across all usernames: looser, so one address can't spray
///   guesses over many accounts.
pub struct LoginLimits {
    per_ip: Limiter,
    per_user_ip: Limiter,
}

impl LoginLimits {
    pub fn new(max_per_ip: usize, max_per_user_ip: usize, window: Duration) -> Self {
        LoginLimits { per_ip: Limiter::new(max_per_ip, window), per_user_ip: Limiter::new(max_per_user_ip, window) }
    }

    /// The IP comes first and can't contain `|`, so the pair key is unambiguous.
    fn pair(ip: &str, user: &str) -> String {
        format!("{ip}|{user}")
    }

    /// `Err(retry_after)` (the longer wait) if either limit is used up.
    pub fn check(&self, ip: &str, user: &str, now: Instant) -> Result<(), Duration> {
        let wait = [self.per_ip.check(ip, now), self.per_user_ip.check(&Self::pair(ip, user), now)]
            .into_iter()
            .filter_map(Result::err)
            .max();
        wait.map_or(Ok(()), Err)
    }

    /// Reserve one attempt on both limits before the password is checked.
    /// The reservation counts as a failure unless `succeeded_after_begin`
    /// releases it, so parallel guesses are bounded by the limit.
    pub fn begin(&self, ip: &str, user: &str, now: Instant) -> Result<(), Duration> {
        self.per_ip.try_acquire(ip, now)?;
        if let Err(wait) = self.per_user_ip.try_acquire(&Self::pair(ip, user), now) {
            self.per_ip.release(ip, now);
            return Err(wait);
        }
        Ok(())
    }

    /// A correct password after `begin`: drop the IP reservation (successes
    /// don't count against the address) and clear the pair's failures.
    pub fn succeeded_after_begin(&self, ip: &str, user: &str, at: Instant) {
        self.per_ip.release(ip, at);
        self.succeeded(ip, user);
    }

    pub fn failed(&self, ip: &str, user: &str, now: Instant) {
        self.per_ip.record(ip, now);
        self.per_user_ip.record(&Self::pair(ip, user), now);
    }

    /// A correct password clears that pair's failures (not the IP's total).
    pub fn succeeded(&self, ip: &str, user: &str) {
        self.per_user_ip.clear(&Self::pair(ip, user));
    }

    pub fn prune(&self, now: Instant) {
        self.per_ip.prune(now);
        self.per_user_ip.prune(now);
    }
}

/// Seconds to put in `Retry-After`, rounded up.
pub fn retry_secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_nanos() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    #[test]
    fn blocks_after_max_and_reports_retry_after() {
        let l = Limiter::new(5, 15 * MIN);
        let t0 = Instant::now();
        for i in 0..5 {
            assert!(l.check("alice", t0 + Duration::from_secs(i)).is_ok());
            l.record("alice", t0 + Duration::from_secs(i));
        }
        let wait = l.check("alice", t0 + Duration::from_secs(10)).unwrap_err();
        // oldest failure at t0 expires at t0+15min
        assert_eq!(wait, 15 * MIN - Duration::from_secs(10));
        assert_eq!(retry_secs(wait), 890);
        // other keys unaffected
        assert!(l.check("bob", t0).is_ok());
    }

    #[test]
    fn window_slides() {
        let l = Limiter::new(2, 15 * MIN);
        let t0 = Instant::now();
        l.record("ip", t0);
        l.record("ip", t0 + 5 * MIN);
        assert!(l.check("ip", t0 + 6 * MIN).is_err());
        // first one ages out at 15 min
        assert!(l.check("ip", t0 + 15 * MIN).is_ok());
        l.record("ip", t0 + 15 * MIN);
        assert!(l.check("ip", t0 + 16 * MIN).is_err());
        assert!(l.check("ip", t0 + 20 * MIN).is_ok());
    }

    #[test]
    fn clear_and_prune() {
        let l = Limiter::new(1, MIN);
        let t0 = Instant::now();
        l.record("a", t0);
        l.record("b", t0);
        assert!(l.check("a", t0).is_err());
        l.clear("a");
        assert!(l.check("a", t0).is_ok());
        l.prune(t0 + 2 * MIN);
        assert_eq!(l.keys(), 0);
    }

    #[test]
    fn login_failures_are_keyed_on_username_and_ip() {
        let l = LoginLimits::new(10, 5, 15 * MIN);
        let t0 = Instant::now();
        // An attacker fails 5 times for alice from their address...
        for _ in 0..5 {
            assert!(l.check("6.6.6.6", "alice", t0).is_ok());
            l.failed("6.6.6.6", "alice", t0);
        }
        // ...and is stopped for alice,
        assert!(l.check("6.6.6.6", "alice", t0).is_err());
        // but alice herself, from her own network, is not locked out.
        assert!(l.check("1.2.3.4", "alice", t0).is_ok());
        // The attacker's address still has room for other usernames, up to the per-IP total.
        for u in ["bob", "carol", "dave", "erin", "frank"] {
            assert!(l.check("6.6.6.6", u, t0).is_ok());
            l.failed("6.6.6.6", u, t0);
        }
        // 10 failures from that IP: every username is refused from it now.
        assert!(l.check("6.6.6.6", "zed", t0).is_err());
        assert!(l.check("1.2.3.4", "zed", t0).is_ok());
        // Everything ages out.
        assert!(l.check("6.6.6.6", "alice", t0 + 15 * MIN).is_ok());
    }

    #[test]
    fn login_success_clears_only_that_pair() {
        let l = LoginLimits::new(10, 2, 15 * MIN);
        let t0 = Instant::now();
        l.failed("1.1.1.1", "alice", t0);
        l.failed("1.1.1.1", "alice", t0);
        l.failed("2.2.2.2", "alice", t0);
        l.failed("2.2.2.2", "alice", t0);
        assert!(l.check("1.1.1.1", "alice", t0).is_err());
        l.succeeded("1.1.1.1", "alice");
        assert!(l.check("1.1.1.1", "alice", t0).is_ok());
        assert!(l.check("2.2.2.2", "alice", t0).is_err());
        l.prune(t0 + 16 * MIN);
        assert_eq!(l.per_ip.keys() + l.per_user_ip.keys(), 0);
    }

    #[test]
    fn begin_bounds_parallel_attempts() {
        // Regression (audit 2026-12-23 H1): 40 attempts started before any
        // finished must not all get through a limit of 5 per user+IP.
        let l = LoginLimits::new(10, 5, 15 * MIN);
        let t0 = Instant::now();
        let started = (0..40).filter(|_| l.begin("6.6.6.6", "alice", t0).is_ok()).count();
        assert_eq!(started, 5);
        // Per-IP total holds too, across usernames.
        let others = ["b", "c", "d", "e", "f", "g", "h"].iter().filter(|u| l.begin("6.6.6.6", u, t0).is_ok()).count();
        assert_eq!(others, 5);
    }

    #[test]
    fn begin_then_success_frees_the_slots() {
        let l = LoginLimits::new(2, 2, 15 * MIN);
        let t0 = Instant::now();
        for _ in 0..10 {
            assert!(l.begin("1.1.1.1", "alice", t0).is_ok());
            l.succeeded_after_begin("1.1.1.1", "alice", t0);
        }
        assert_eq!(l.per_ip.keys() + l.per_user_ip.keys(), 0);
    }

    #[test]
    fn memory_per_key_is_bounded() {
        let l = Limiter::new(3, MIN);
        let t0 = Instant::now();
        for i in 0..100 {
            l.record("x", t0 + Duration::from_millis(i));
        }
        assert_eq!(l.lock().get("x").unwrap().len(), 3);
    }
}
