//! In-memory sliding-window limiter (failed logins per IP / per username, sign-ups per IP).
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
    fn memory_per_key_is_bounded() {
        let l = Limiter::new(3, MIN);
        let t0 = Instant::now();
        for i in 0..100 {
            l.record("x", t0 + Duration::from_millis(i));
        }
        assert_eq!(l.lock().get("x").unwrap().len(), 3);
    }
}
