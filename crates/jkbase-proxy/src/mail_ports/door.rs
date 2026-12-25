//! The first check on a connection, before a byte is read: how fast its address opens new ones,
//! how many it has open if that is limited here, and how many are open in all.

use super::AddressKey;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Addresses remembered at most. Beyond it a new address isn't rate-limited (the global limit
/// still holds): refusing would let a crowd lock everybody else out.
const MAX_TRACKED: usize = 100_000;

pub(crate) struct Door {
    open: Arc<Semaphore>,
    by_address: Arc<ByAddress>,
    /// Connections an address may open at once, and gets back over a minute.
    burst: f64,
    recent: Mutex<Recent>,
    max_tracked: usize,
}

/// What each address has open.
struct ByAddress {
    most: usize,
    open: Mutex<HashMap<AddressKey, usize>>,
}

/// Why there is no place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Closed {
    /// The address opens them too fast.
    Rate,
    /// It has all it may have at once.
    Address,
    /// Everybody together has.
    Full,
}

/// A place for one connection, given back on drop.
pub(crate) struct Place {
    _of_all: OwnedSemaphorePermit,
    _of_address: Share,
}

/// One of an address's own.
struct Share {
    of: Arc<ByAddress>,
    who: AddressKey,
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
    pub(crate) fn new(new_per_minute: u32, open_total: usize) -> Door {
        Door {
            open: Arc::new(Semaphore::new(open_total)),
            by_address: ByAddress::up_to(usize::MAX),
            burst: f64::from(new_per_minute),
            recent: Mutex::new(Recent {
                by_address: HashMap::new(),
                swept: None,
            }),
            max_tracked: MAX_TRACKED,
        }
    }

    /// At most this many at once from one address. Unlimited unless set.
    pub(crate) fn open_per_address(mut self, most: usize) -> Door {
        self.by_address = ByAddress::up_to(most);
        self
    }

    /// A place for one connection, held until it is dropped; `Err` = turn it away.
    pub(crate) fn enter(&self, ip: IpAddr, now: Instant) -> Result<Place, Closed> {
        let who = ip.into();
        if !self.under_rate(who, now) {
            return Err(Closed::Rate);
        }
        let of_address = self.by_address.share(who).ok_or(Closed::Address)?;
        let of_all = self.open.clone().try_acquire_owned();
        Ok(Place {
            _of_all: of_all.map_err(|_| Closed::Full)?,
            _of_address: of_address,
        })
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

impl ByAddress {
    fn up_to(most: usize) -> Arc<Self> {
        let open = Mutex::default();
        Arc::new(Self { most, open })
    }

    /// Counted and taken under one lock.
    fn share(self: &Arc<Self>, who: AddressKey) -> Option<Share> {
        let mut open = self.open.lock().unwrap();
        let has = open.get(&who).copied().unwrap_or(0);
        if has >= self.most {
            return None;
        }
        open.insert(who, has + 1);
        let of = self.clone();
        Some(Share { of, who })
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let mut open = self.of.open.lock().unwrap();
        if let Some(has) = open.get_mut(&self.who) {
            *has -= 1;
            if *has == 0 {
                open.remove(&self.who);
            }
        }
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
        Door::new(new_per_minute, open_total)
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn an_address_gets_its_minute_and_no_more() {
        let (d, t) = (door(60, 1000), Instant::now());
        for i in 0..60 {
            assert!(d.enter(ip("192.0.2.1"), t).is_ok(), "{i}");
        }
        assert!(d.enter(ip("192.0.2.1"), t).is_err());
        assert!(d.enter(ip("192.0.2.2"), t).is_ok(), "someone else");
        // One a second comes back; asking while refused costs nothing.
        let later = t + Duration::from_millis(1500);
        assert!(d.enter(ip("192.0.2.1"), later).is_ok());
        assert!(d.enter(ip("192.0.2.1"), later).is_err());
        // Never more than a minute's worth, however long it was away.
        let long = t + Duration::from_secs(3600);
        let n = (0..100).filter(|_| d.enter(ip("192.0.2.1"), long).is_ok());
        assert_eq!(n.count(), 60);
    }

    #[test]
    fn an_ipv6_network_is_one_address_and_a_mapped_ipv4_is_the_ipv4() {
        let (d, t) = (door(1, 1000), Instant::now());
        assert!(d.enter(ip("2001:db8:0:1::1"), t).is_ok());
        assert!(d.enter(ip("2001:db8:0:1:ffff::2"), t).is_err());
        assert!(d.enter(ip("2001:db8:0:2::1"), t).is_ok());
        assert!(d.enter(ip("192.0.2.1"), t).is_ok());
        assert!(d.enter(ip("::ffff:192.0.2.1"), t).is_err());
        assert!(d.enter(ip("::ffff:192.0.2.2"), t).is_ok());
    }

    #[test]
    fn a_place_is_free_again_once_dropped() {
        let (d, t) = (door(60, 2), Instant::now());
        let a = d.enter(ip("192.0.2.1"), t).unwrap();
        let _b = d.enter(ip("192.0.2.2"), t).unwrap();
        assert!(d.enter(ip("192.0.2.3"), t).is_err());
        drop(a);
        assert!(d.enter(ip("192.0.2.3"), t).is_ok());
    }

    #[test]
    fn an_address_has_its_share_and_a_refusal_costs_nobody_a_place() {
        let (d, t) = (door(60, 3).open_per_address(2), Instant::now());
        let a = d.enter(ip("2001:db8:0:1::1"), t).unwrap();
        let _b = d.enter(ip("2001:db8:0:1::2"), t).unwrap();
        for _ in 0..3 {
            let more = d.enter(ip("2001:db8:0:1::3"), t);
            assert_eq!(more.err(), Some(Closed::Address));
        }
        let c = d.enter(ip("192.0.2.1"), t).unwrap();
        // Nor does one that all together are too many for keep a part of its address's.
        for _ in 0..3 {
            assert_eq!(d.enter(ip("192.0.2.1"), t).err(), Some(Closed::Full));
        }
        assert_eq!(
            d.by_address.open.lock().unwrap()[&ip("192.0.2.1").into()],
            1
        );
        drop(a);
        let again = d.enter(ip("2001:db8:0:1::4"), t);
        assert!(again.is_ok());
        drop((_b, c, again));
        assert!(d.by_address.open.lock().unwrap().is_empty());
    }

    #[test]
    fn the_table_stays_bounded_and_forgets_the_quiet() {
        let mut d = door(60, 1000);
        d.max_tracked = 2;
        let t = Instant::now();
        let len = |d: &Door| d.recent.lock().unwrap().by_address.len();
        for i in 1..=5 {
            assert!(d.enter(ip(&format!("192.0.2.{i}")), t).is_ok(), "{i}");
        }
        assert_eq!(len(&d), 2);
        assert!(d.enter(ip("192.0.2.9"), t + Duration::from_secs(2)).is_ok());
        assert_eq!(len(&d), 1, "the first two had their allowance back");
    }
}
