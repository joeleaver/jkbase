//! The first check on a connection, before a byte is read: how fast its address opens new ones,
//! and how many are open in all.

use super::{AddressKey, MailLimits};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Addresses remembered at most. Beyond it a new address isn't rate-limited (the global limit
/// still holds): refusing would let a crowd lock everybody else out.
const MAX_TRACKED: usize = 100_000;

pub(super) struct Door {
    open: Arc<Semaphore>,
    /// Connections an address may open at once, and gets back over a minute.
    burst: f64,
    recent: Mutex<Recent>,
    max_tracked: usize,
}

struct Recent {
    by_address: HashMap<AddressKey, Bucket>,
    swept: Option<Instant>,
}

struct Bucket {
    left: f64,
    at: Instant,
}

impl Bucket {
    fn refilled(&self, burst: f64, now: Instant) -> f64 {
        let back = now.saturating_duration_since(self.at).as_secs_f64() * burst / 60.0;
        (self.left + back).min(burst)
    }
}

impl Door {
    pub(super) fn new(limits: &MailLimits) -> Door {
        Door {
            open: Arc::new(Semaphore::new(limits.open_total)),
            burst: f64::from(limits.new_per_minute),
            recent: Mutex::new(Recent {
                by_address: HashMap::new(),
                swept: None,
            }),
            max_tracked: MAX_TRACKED,
        }
    }

    /// A place for one connection, held until it is dropped; `None` = close it.
    pub(super) fn enter(&self, ip: IpAddr, now: Instant) -> Option<OwnedSemaphorePermit> {
        if !self.under_rate(ip.into(), now) {
            return None;
        }
        self.open.clone().try_acquire_owned().ok()
    }

    fn under_rate(&self, who: AddressKey, now: Instant) -> bool {
        let mut recent = self.recent.lock().unwrap();
        recent.sweep(self.burst, self.max_tracked, now);
        if let Some(b) = recent.by_address.get_mut(&who) {
            let left = b.refilled(self.burst, now);
            let ok = left >= 1.0;
            *b = Bucket {
                left: if ok { left - 1.0 } else { left },
                at: now,
            };
            return ok;
        }
        if self.burst < 1.0 {
            return false;
        }
        if recent.by_address.len() < self.max_tracked {
            let left = self.burst - 1.0;
            recent.by_address.insert(who, Bucket { left, at: now });
        }
        true
    }
}

impl Recent {
    /// Forget addresses that have their whole allowance back: once a minute, or once a second
    /// while the table is full.
    fn sweep(&mut self, burst: f64, max: usize, now: Instant) {
        let every = Duration::from_secs(if self.by_address.len() >= max { 1 } else { 60 });
        if self
            .swept
            .is_some_and(|t| now.saturating_duration_since(t) < every)
        {
            return;
        }
        self.swept = Some(now);
        self.by_address
            .retain(|_, b| b.refilled(burst, now) < burst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn door(new_per_minute: u32, open_total: usize) -> Door {
        Door::new(&MailLimits {
            new_per_minute,
            open_total,
            ..Default::default()
        })
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn an_address_gets_its_minute_and_no_more() {
        let (d, t) = (door(60, 1000), Instant::now());
        for i in 0..60 {
            assert!(d.enter(ip("192.0.2.1"), t).is_some(), "{i}");
        }
        assert!(d.enter(ip("192.0.2.1"), t).is_none());
        assert!(d.enter(ip("192.0.2.2"), t).is_some(), "someone else");
        // One a second comes back; asking while refused costs nothing.
        let later = t + Duration::from_millis(1500);
        assert!(d.enter(ip("192.0.2.1"), later).is_some());
        assert!(d.enter(ip("192.0.2.1"), later).is_none());
        // Never more than a minute's worth, however long it was away.
        let long = t + Duration::from_secs(3600);
        let n = (0..100).filter(|_| d.enter(ip("192.0.2.1"), long).is_some());
        assert_eq!(n.count(), 60);
    }

    #[test]
    fn an_ipv6_network_is_one_address_and_a_mapped_ipv4_is_the_ipv4() {
        let (d, t) = (door(1, 1000), Instant::now());
        assert!(d.enter(ip("2001:db8:0:1::1"), t).is_some());
        assert!(d.enter(ip("2001:db8:0:1:ffff::2"), t).is_none());
        assert!(d.enter(ip("2001:db8:0:2::1"), t).is_some());
        assert!(d.enter(ip("192.0.2.1"), t).is_some());
        assert!(d.enter(ip("::ffff:192.0.2.1"), t).is_none());
        assert!(d.enter(ip("::ffff:192.0.2.2"), t).is_some());
    }

    #[test]
    fn a_place_is_free_again_once_dropped() {
        let (d, t) = (door(60, 2), Instant::now());
        let a = d.enter(ip("192.0.2.1"), t).unwrap();
        let _b = d.enter(ip("192.0.2.2"), t).unwrap();
        assert!(d.enter(ip("192.0.2.3"), t).is_none());
        drop(a);
        assert!(d.enter(ip("192.0.2.3"), t).is_some());
    }

    #[test]
    fn the_table_stays_bounded_and_forgets_the_quiet() {
        let mut d = door(60, 1000);
        d.max_tracked = 2;
        let t = Instant::now();
        let len = |d: &Door| d.recent.lock().unwrap().by_address.len();
        for i in 1..=5 {
            assert!(d.enter(ip(&format!("192.0.2.{i}")), t).is_some(), "{i}");
        }
        assert_eq!(len(&d), 2);
        assert!(
            d.enter(ip("192.0.2.9"), t + Duration::from_secs(2))
                .is_some()
        );
        assert_eq!(len(&d), 1, "the first two had their allowance back");
    }
}
