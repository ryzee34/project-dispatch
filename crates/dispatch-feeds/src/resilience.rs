//! Retry, circuit-breaker and rate-limit primitives for flaky upstreams.
//!
//! All timing uses `tokio::time::Instant`, so tests run on a paused clock.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use tokio::time::Instant;

/// Exponential backoff with full jitter (AWS architecture blog, 2015):
/// attempt n waits a uniform random time in [0, min(cap, base * 2^n)].
/// Full jitter spreads retries from many clients so they don't arrive in
/// lockstep after an outage.
#[derive(Clone, Debug)]
pub struct Backoff {
    pub base: Duration,
    pub cap: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base: Duration::from_millis(250),
            cap: Duration::from_secs(10),
        }
    }
}

impl Backoff {
    pub fn ceiling(&self, attempt: u32) -> Duration {
        let exp = self
            .base
            .saturating_mul(1u32.checked_shl(attempt.min(20)).unwrap_or(u32::MAX));
        exp.min(self.cap)
    }

    pub fn delay(&self, attempt: u32) -> Duration {
        self.ceiling(attempt).mul_f64(jitter())
    }
}

/// A uniform sample in [0, 1) from a SplitMix64 stream. Quality is plenty
/// for jitter and it keeps the crate free of an RNG dependency.
fn jitter() -> f64 {
    static STATE: AtomicU64 = AtomicU64::new(0);
    let seed = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 11) as f64 / (1u64 << 53) as f64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakerState {
    Closed,
    Open,
    HalfOpen,
}

#[derive(Debug)]
enum Inner {
    Closed { failures: u32 },
    Open { until: Instant, cooldown: Duration },
    HalfOpen { probing: bool, cooldown: Duration },
}

/// Stops calling an upstream that keeps failing, then lets one probe through
/// after a cooldown. A failed probe doubles the cooldown (up to `max_cooldown`)
/// so a dead feed costs one request every few minutes, not one per poll.
#[derive(Debug)]
pub struct CircuitBreaker {
    threshold: u32,
    cooldown: Duration,
    max_cooldown: Duration,
    inner: Mutex<Inner>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BreakerSnapshot {
    pub state: BreakerState,
    pub consecutive_failures: u32,
    /// Seconds until the next probe is allowed, when open.
    pub retry_in_s: Option<u64>,
}

impl CircuitBreaker {
    pub fn new(threshold: u32, cooldown: Duration, max_cooldown: Duration) -> Self {
        Self {
            threshold: threshold.max(1),
            cooldown,
            max_cooldown,
            inner: Mutex::new(Inner::Closed { failures: 0 }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding this lock can't leave the state half-written
        // (every update is a single assignment), so poisoning is safe to ignore.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// May a request go out now? In half-open state only one probe at a time.
    pub fn allow(&self) -> bool {
        let mut s = self.lock();
        match *s {
            Inner::Closed { .. } => true,
            Inner::Open { until, cooldown } if Instant::now() >= until => {
                *s = Inner::HalfOpen {
                    probing: true,
                    cooldown,
                };
                true
            }
            Inner::Open { .. } => false,
            Inner::HalfOpen { probing: true, .. } => false,
            Inner::HalfOpen {
                probing: false,
                cooldown,
            } => {
                *s = Inner::HalfOpen {
                    probing: true,
                    cooldown,
                };
                true
            }
        }
    }

    pub fn on_success(&self) {
        *self.lock() = Inner::Closed { failures: 0 };
    }

    pub fn on_failure(&self) {
        let mut s = self.lock();
        let now = Instant::now();
        *s = match *s {
            Inner::Closed { failures } if failures + 1 >= self.threshold => Inner::Open {
                until: now + self.cooldown,
                cooldown: self.cooldown,
            },
            Inner::Closed { failures } => Inner::Closed {
                failures: failures + 1,
            },
            Inner::HalfOpen { cooldown, .. } | Inner::Open { cooldown, .. } => {
                let next = cooldown.saturating_mul(2).min(self.max_cooldown);
                Inner::Open {
                    until: now + next,
                    cooldown: next,
                }
            }
        };
    }

    pub fn snapshot(&self) -> BreakerSnapshot {
        let s = self.lock();
        match *s {
            Inner::Closed { failures } => BreakerSnapshot {
                state: BreakerState::Closed,
                consecutive_failures: failures,
                retry_in_s: None,
            },
            Inner::Open { until, .. } => BreakerSnapshot {
                state: BreakerState::Open,
                consecutive_failures: self.threshold,
                retry_in_s: Some(until.saturating_duration_since(Instant::now()).as_secs()),
            },
            Inner::HalfOpen { .. } => BreakerSnapshot {
                state: BreakerState::HalfOpen,
                consecutive_failures: self.threshold,
                retry_in_s: None,
            },
        }
    }
}

/// A token bucket shared by every caller of one upstream host, so the
/// service stays inside a provider's published rate limit however many
/// pollers run.
#[derive(Debug)]
pub struct TokenBucket {
    capacity: f64,
    per_sec: f64,
    inner: Mutex<(f64, Instant)>,
}

impl TokenBucket {
    pub fn new(capacity: u32, per_sec: f64) -> Self {
        Self {
            capacity: f64::from(capacity),
            per_sec,
            inner: Mutex::new((f64::from(capacity), Instant::now())),
        }
    }

    /// Takes a token if one is available, else returns how long until one is.
    pub fn try_acquire(&self) -> Result<(), Duration> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let (tokens, last) = *g;
        let tokens =
            (tokens + now.duration_since(last).as_secs_f64() * self.per_sec).min(self.capacity);
        if tokens >= 1.0 {
            *g = (tokens - 1.0, now);
            Ok(())
        } else {
            *g = (tokens, now);
            Err(Duration::from_secs_f64((1.0 - tokens) / self.per_sec))
        }
    }

    /// Waits for a token, up to `max_wait`. Returns false on timeout.
    pub async fn acquire(&self, max_wait: Duration) -> bool {
        let deadline = Instant::now() + max_wait;
        loop {
            match self.try_acquire() {
                Ok(()) => return true,
                Err(wait) if Instant::now() + wait <= deadline => tokio::time::sleep(wait).await,
                Err(_) => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        let b = Backoff {
            base: Duration::from_millis(100),
            cap: Duration::from_secs(2),
        };
        assert_eq!(b.ceiling(0), Duration::from_millis(100));
        assert_eq!(b.ceiling(3), Duration::from_millis(800));
        assert_eq!(b.ceiling(10), Duration::from_secs(2));
        assert_eq!(b.ceiling(u32::MAX), Duration::from_secs(2));
        for i in 0..200 {
            assert!(b.delay(i % 6) <= b.ceiling(i % 6));
        }
    }

    #[test]
    fn jitter_is_spread_out() {
        let xs: Vec<f64> = (0..1000).map(|_| jitter()).collect();
        assert!(xs.iter().all(|x| (0.0..1.0).contains(x)));
        let mean = xs.iter().sum::<f64>() / xs.len() as f64;
        assert!((mean - 0.5).abs() < 0.05, "{mean}");
    }

    #[tokio::test(start_paused = true)]
    async fn breaker_opens_probes_and_backs_off() {
        let b = CircuitBreaker::new(3, Duration::from_secs(30), Duration::from_secs(300));
        for _ in 0..2 {
            assert!(b.allow());
            b.on_failure();
        }
        assert_eq!(b.snapshot().state, BreakerState::Closed);
        b.on_failure();
        assert_eq!(b.snapshot().state, BreakerState::Open);
        assert!(!b.allow());

        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(b.allow(), "one probe after the cooldown");
        assert!(!b.allow(), "only one probe at a time");
        b.on_failure();
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(!b.allow(), "a failed probe doubles the cooldown");
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(b.allow());
        b.on_success();
        assert_eq!(b.snapshot().state, BreakerState::Closed);
        assert!(b.allow());
    }

    #[tokio::test(start_paused = true)]
    async fn bucket_limits_rate() {
        let tb = TokenBucket::new(2, 1.0);
        assert!(tb.try_acquire().is_ok());
        assert!(tb.try_acquire().is_ok());
        let wait = tb.try_acquire().unwrap_err();
        assert!(wait <= Duration::from_secs(1));
        let start = Instant::now();
        assert!(tb.acquire(Duration::from_secs(5)).await);
        assert!(start.elapsed() >= Duration::from_millis(900));
        assert!(
            !tb.acquire(Duration::from_millis(10)).await,
            "gives up past the deadline"
        );
    }
}
