//! Rolling-window rate limiter.
//!
//! Port of `src/rateLimiter.ts` (`RollingWindowRateLimiter`). Caps how many LLM
//! calls Lexis performs in a sliding time window, protecting the (usually local)
//! inference server from burning GPU cycles when chat spams.
//!
//! All numeric values are `f64` to match JS `number` semantics exactly (ADR-003).
//! `now` is passed explicitly (milliseconds since epoch) so the limiter is
//! deterministic and testable; the app supplies the current time.

/// Milliseconds since the Unix epoch, as a JS-style number.
pub fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

/// Port of `RollingWindowRateLimiter` (`src/rateLimiter.ts:7`).
#[derive(Debug)]
pub struct RollingWindowRateLimiter {
    max_requests: f64,
    window_ms: f64,
    timestamps: Vec<f64>,
}

impl RollingWindowRateLimiter {
    pub fn new(max_requests: f64, window_ms: f64) -> Self {
        Self {
            max_requests,
            window_ms,
            timestamps: Vec::new(),
        }
    }

    /// JS `get maxRequests()`.
    pub fn max_requests(&self) -> f64 {
        self.max_requests
    }

    /// JS `get windowMs()`.
    pub fn window_ms(&self) -> f64 {
        self.window_ms
    }

    /// Milliseconds to wait until a slot is available (0 if available now).
    /// Prunes timestamps that have fallen out of the window (mutates state).
    pub fn wait_time(&mut self, now: f64) -> f64 {
        let cutoff = now - self.window_ms;
        self.timestamps.retain(|&t| t > cutoff);
        if (self.timestamps.len() as f64) < self.max_requests {
            0.0
        } else {
            self.timestamps[0] + self.window_ms - now
        }
    }

    /// Try to take a slot. Returns true if accepted, false if the window is full.
    pub fn try_acquire(&mut self, now: f64) -> bool {
        if self.wait_time(now) > 0.0 {
            return false;
        }
        self.timestamps.push(now);
        true
    }

    /// How many slots are currently consumed in the window.
    pub fn pending(&mut self, now: f64) -> f64 {
        let cutoff = now - self.window_ms;
        self.timestamps.retain(|&t| t > cutoff);
        self.timestamps.len() as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact sequence run against the JS original (`dist/rateLimiter.js`) on
    /// 2026-11-25; the Rust port must reproduce every result.
    #[test]
    fn matches_js_original_sequence() {
        let mut rl = RollingWindowRateLimiter::new(3.0, 1000.0);
        assert!(rl.try_acquire(0.0));
        assert!(rl.try_acquire(100.0));
        assert!(rl.try_acquire(200.0));
        assert!(!rl.try_acquire(300.0));
        assert_eq!(rl.pending(300.0), 3.0);
        assert!(rl.try_acquire(1000.0));
        assert_eq!(rl.pending(1000.0), 3.0);
        assert_eq!(rl.wait_time(1000.0), 100.0);
        assert!(rl.try_acquire(1200.0));
        assert_eq!(rl.pending(1200.0), 2.0);
        assert_eq!(rl.wait_time(2000.0), 0.0);
        assert_eq!(rl.max_requests(), 3.0);
        assert_eq!(rl.window_ms(), 1000.0);
    }

    #[test]
    fn wait_time_zero_when_under_limit() {
        let mut rl = RollingWindowRateLimiter::new(2.0, 1000.0);
        assert_eq!(rl.wait_time(0.0), 0.0);
        assert!(rl.try_acquire(0.0));
        assert_eq!(rl.wait_time(500.0), 0.0);
    }

    #[test]
    fn boundary_timestamp_is_pruned() {
        // A timestamp exactly at `now - windowMs` is NOT kept (JS filter is `t > cutoff`).
        let mut rl = RollingWindowRateLimiter::new(1.0, 1000.0);
        assert!(rl.try_acquire(0.0)); // timestamps=[0]
                                      // At now=1000, cutoff=0, t=0 is not > 0 → pruned → slot free.
        assert!(rl.try_acquire(1000.0));
        assert_eq!(rl.pending(1000.0), 1.0);
    }
}
