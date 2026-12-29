//! The provider's purge limits hold for the whole ACCOUNT, which other projects share: a tenant
//! overwriting files in a loop must not use them up. So this server takes half of each.

use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// A token bucket whose callers wait their turn.
pub struct Bucket {
    burst: f64,
    per_sec: f64,
    state: Mutex<(f64, Instant)>,
}

impl Bucket {
    pub fn new(burst: u32, per_sec: f64) -> Self {
        let burst = f64::from(burst);
        Self {
            burst,
            per_sec,
            state: Mutex::new((burst, Instant::now())),
        }
    }

    /// Take a token, waiting for it if there is none. Taken at once, so waiters queue in order; a
    /// caller that gives up has spent its token.
    pub async fn take(&self) {
        let wait = {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            let grown = now.duration_since(s.1).as_secs_f64() * self.per_sec;
            *s = ((s.0 + grown).min(self.burst) - 1.0, now);
            Duration::from_secs_f64((-s.0).max(0.0) / self.per_sec)
        };
        tokio::time::sleep(wait).await;
    }
}

/// Bunny: single files 120 at once and 5 a second; whole zones 20 at once and one per 2 seconds.
pub struct PurgeLimits {
    pub files: Bucket,
    pub zones: Bucket,
}

impl Default for PurgeLimits {
    fn default() -> Self {
        Self {
            files: Bucket::new(60, 2.5),
            zones: Bucket::new(10, 0.25),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_burst_goes_through_and_then_one_at_a_time() {
        let b = Bucket::new(3, 0.5);
        let t = Instant::now();
        for _ in 0..3 {
            b.take().await;
        }
        assert_eq!(t.elapsed(), Duration::ZERO);
        b.take().await;
        assert!(t.elapsed() >= Duration::from_secs(2));
        // Those waiting together are let through apart.
        let t = Instant::now();
        tokio::join!(b.take(), b.take());
        assert!(t.elapsed() >= Duration::from_secs(4));
        // A long rest doesn't save up more than the burst.
        tokio::time::sleep(Duration::from_secs(3600)).await;
        let t = Instant::now();
        for _ in 0..4 {
            b.take().await;
        }
        assert!(t.elapsed() >= Duration::from_secs(2));
    }
}
