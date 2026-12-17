//! Per-key sliding-window rate limiter.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

/// Outcome of asking the limiter whether a request may proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Allowed,
    Limited,
}

/// Allows at most `max_requests` per `window` for each key. Keys are kept for the life of the
/// limiter; callers with an unbounded key space must create a fresh limiter periodically.
pub struct SlidingWindowLimiter {
    window: Duration,
    max_requests: usize,
    hits: HashMap<String, VecDeque<Instant>>,
}

impl SlidingWindowLimiter {
    pub fn new(window: Duration, max_requests: usize) -> Self {
        Self {
            window,
            max_requests,
            hits: HashMap::new(),
        }
    }

    /// Asks whether a request for `key` made at `now` may proceed. Allowed requests are
    /// recorded; limited requests are not.
    pub fn admit(&mut self, key: &str, now: Instant) -> Admission {
        let recent = self.hits.entry(key.to_owned()).or_default();
        while recent
            .front()
            .is_some_and(|&oldest| now.duration_since(oldest) >= self.window)
        {
            recent.pop_front();
        }
        if recent.len() >= self.max_requests {
            return Admission::Limited;
        }
        recent.push_back(now);
        Admission::Allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rate_limit_allows_up_to_max_requests_per_window() {
        let mut limiter = SlidingWindowLimiter::new(Duration::from_secs(60), 2);
        let start = Instant::now();

        assert_eq!(limiter.admit("alice", start), Admission::Allowed);
        assert_eq!(limiter.admit("alice", start), Admission::Allowed);
        assert_eq!(limiter.admit("alice", start), Admission::Limited);
    }

    #[test]
    fn test_rate_limit_tracks_each_key_separately() {
        let mut limiter = SlidingWindowLimiter::new(Duration::from_secs(60), 1);
        let start = Instant::now();

        assert_eq!(limiter.admit("alice", start), Admission::Allowed);
        assert_eq!(limiter.admit("bob", start), Admission::Allowed);
    }

    #[test]
    fn test_rate_limit_admits_again_after_window_passes() {
        let mut limiter = SlidingWindowLimiter::new(Duration::from_secs(60), 1);
        let start = Instant::now();
        limiter.admit("alice", start);

        let later = start + Duration::from_secs(61);

        assert_eq!(limiter.admit("alice", later), Admission::Allowed);
    }
}
