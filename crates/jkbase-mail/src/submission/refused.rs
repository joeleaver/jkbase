//! Addresses the server just named nobody for, refused at accept before they take a slot.
//!
//! A VM whose project can't send learns so at its first connect (`554`), after one gateway lookup
//! that held one of its address's accept slots. Without this it could reconnect at once and hold
//! slots again for as long as its next lookups wait for their turn (up to
//! [`crate::api::keygate::LOOKUP_WAIT`] each), and enough such VMs could keep most of the
//! submission pool busy with lookups that will only refuse. Remembered for [`REFUSED_TTL`]: an
//! address refused moments ago is told to retry later without a slot or a lookup, so each costs
//! the pool one lookup per TTL however often it connects. A project approved or unpaused in that
//! window waits out the rest of it.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// How long a refusal is remembered.
pub const REFUSED_TTL: Duration = Duration::from_secs(10);
/// Addresses remembered at once. The bridge is a /24, so this is never reached in practice; past
/// it a refusal simply isn't remembered (the per-address pool and the key gate's per-source rate
/// still bound that address).
pub const REFUSED_MAX: usize = 4096;

#[derive(Default)]
pub struct RefusedCache {
    until: Mutex<HashMap<IpAddr, Instant>>,
}

impl RefusedCache {
    /// Was `ip` refused within the last [`REFUSED_TTL`]?
    pub fn holds(&self, ip: IpAddr) -> bool {
        let mut m = self.until.lock().unwrap();
        match m.get(&ip) {
            Some(t) if Instant::now() < *t => true,
            Some(_) => {
                m.remove(&ip);
                false
            }
            None => false,
        }
    }

    /// Remember that the server named nobody for `ip`.
    pub fn remember(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut m = self.until.lock().unwrap();
        if m.len() >= REFUSED_MAX {
            m.retain(|_, t| now < *t);
            if m.len() >= REFUSED_MAX {
                return;
            }
        }
        m.insert(ip, now + REFUSED_TTL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_refusal_is_remembered_for_its_ttl() {
        let c = RefusedCache::default();
        let a: IpAddr = "172.16.0.9".parse().unwrap();
        let b: IpAddr = "172.16.0.10".parse().unwrap();
        assert!(!c.holds(a));
        c.remember(a);
        assert!(c.holds(a) && !c.holds(b));
        tokio::time::advance(REFUSED_TTL - Duration::from_millis(1)).await;
        assert!(c.holds(a));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!c.holds(a));
        assert!(
            c.until.lock().unwrap().is_empty(),
            "an expired entry is dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_cache_is_bounded() {
        let c = RefusedCache::default();
        for i in 0..REFUSED_MAX as u32 {
            c.remember(IpAddr::from(i.to_be_bytes()));
        }
        let extra: IpAddr = "203.0.113.1".parse().unwrap();
        c.remember(extra);
        assert!(!c.holds(extra), "full of live entries: not remembered");
        tokio::time::advance(REFUSED_TTL).await;
        c.remember(extra);
        assert!(c.holds(extra), "expired entries make room");
        assert_eq!(c.until.lock().unwrap().len(), 1);
    }
}
