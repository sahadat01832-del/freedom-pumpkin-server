use std::sync::Mutex;
use std::time::{Duration, Instant};

use pumpkin_config::PacketLimiterConfig;

/// Multiplier applied to sustained packet rate during a short post-join grace window.
const JOIN_GRACE_RATE_MULT: f64 = 2.0;
/// Multiplier applied to burst capacity during a short post-join grace window.
const JOIN_GRACE_BURST_MULT: f64 = 1.5;

#[derive(Debug)]
struct LimiterState {
    tokens: f64,
    last_update: Instant,
    grace_until: Option<Instant>,
}

/// Token bucket based rate limiter for incoming client packets.
#[derive(Debug)]
pub struct PacketRateLimiter {
    enabled: bool,
    max_rate: f64,
    burst_capacity: f64,
    state: Mutex<LimiterState>,
}

impl PacketRateLimiter {
    #[must_use]
    pub fn new(enabled: bool, max_rate: f64, burst_capacity: f64) -> Self {
        Self {
            enabled,
            max_rate,
            burst_capacity,
            state: Mutex::new(LimiterState {
                tokens: burst_capacity,
                last_update: Instant::now(),
                grace_until: None,
            }),
        }
    }

    #[must_use]
    pub fn from_config(config: &PacketLimiterConfig) -> Self {
        Self::new(
            config.enabled,
            config.max_packet_rate,
            config.burst_capacity,
        )
    }

    /// Grants a temporary post-join burst grace window so legitimate chunk/spawn bursts
    /// and mobile TCP flushes do not kick joining players while still capping extreme floods.
    pub fn grant_join_grace(&self, duration: Duration) {
        if !self.enabled || self.max_rate <= 0.0 || duration.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let until = now + duration;
        state.grace_until = Some(state.grace_until.map_or(until, |prev| prev.max(until)));
        let grace_burst = self.burst_capacity * JOIN_GRACE_BURST_MULT;
        state.tokens = state.tokens.max(grace_burst);
        state.last_update = now;
    }

    /// Checks whether an incoming packet is allowed under the rate limit.
    ///
    /// Returns `true` if the packet is within limits, or `false` if the rate limit is exceeded.
    #[must_use]
    pub fn check_packet(&self) -> bool {
        if !self.enabled || self.max_rate <= 0.0 {
            return true;
        }

        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let elapsed = now.duration_since(state.last_update).as_secs_f64();
        state.last_update = now;

        let in_grace = state.grace_until.is_some_and(|until| now < until);
        if !in_grace {
            state.grace_until = None;
        }
        let (effective_rate, effective_burst) = if in_grace {
            (
                self.max_rate * JOIN_GRACE_RATE_MULT,
                self.burst_capacity * JOIN_GRACE_BURST_MULT,
            )
        } else {
            (self.max_rate, self.burst_capacity)
        };

        state.tokens = (state.tokens + elapsed * effective_rate).min(effective_burst);

        if state.tokens >= 1.0 {
            state.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    #[must_use]
    pub const fn max_rate(&self) -> f64 {
        self.max_rate
    }

    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_allows_packets_within_capacity() {
        let limiter = PacketRateLimiter::new(true, 10.0, 5.0);
        for _ in 0..5 {
            assert!(limiter.check_packet());
        }
        // Burst exhausted
        assert!(!limiter.check_packet());
    }

    #[test]
    fn limiter_disabled() {
        let limiter = PacketRateLimiter::new(false, 10.0, 1.0);
        for _ in 0..100 {
            assert!(limiter.check_packet());
        }
    }

    #[test]
    fn limiter_zero_rate() {
        let limiter = PacketRateLimiter::new(true, 0.0, 1.0);
        for _ in 0..100 {
            assert!(limiter.check_packet());
        }
    }

    #[test]
    fn limiter_join_grace_allows_burst_and_still_caps_flood() {
        let limiter = PacketRateLimiter::new(true, 10.0, 10.0);
        limiter.grant_join_grace(Duration::from_secs(5));
        // 1.5x burst = 15 packets allowed during grace.
        for _ in 0..15 {
            assert!(limiter.check_packet());
        }
        // Flood beyond grace burst is still rejected.
        assert!(!limiter.check_packet());
    }

    #[test]
    fn limiter_join_grace_expires_to_normal_cap() {
        let limiter = PacketRateLimiter::new(true, 10.0, 4.0);
        limiter.grant_join_grace(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(10));
        // After expiry, effective burst drops back to 4 (not 6).
        for _ in 0..4 {
            assert!(limiter.check_packet());
        }
        assert!(!limiter.check_packet());
    }
}
