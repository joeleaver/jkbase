//! What each mail VM's clients have shown so far, by address: who has signed in, and who keeps
//! failing. One count over the mail ports, calendars and contacts (design §4.3).
//!
//! The host can't check a password itself, so it goes by the VM's word: the status of its answers to
//! calendar requests, and for the mail ports what it reports ([`Standings::wrong_passwords`]). The VM
//! isn't trusted: what it says counts for its own project and is kept apart from every other's.

use super::AddressKey;
use crate::mail_dav::DavLimits;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

/// Addresses remembered for one VM. Beyond it the one unheard of for longest is forgotten, those
/// that never signed in first.
const MAX_ADDRESSES: usize = 2_000;
const SWEEP_EVERY: Duration = Duration::from_secs(600);

/// In memory alone: a restart of the server forgets it all.
pub struct Standings {
    limits: DavLimits,
    max_addresses: usize,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    by_vm: HashMap<String, Vm>,
    swept: Option<Instant>,
}

struct Vm {
    by_address: HashMap<AddressKey, Standing>,
    /// Wakes left for those who haven't signed in, as of `at`.
    wakes: f64,
    at: Instant,
    last_wake: Option<Instant>,
}

struct Standing {
    /// When the VM last let this address in.
    signed_in: Option<Instant>,
    wrong: u32,
    /// When the first of `wrong` was.
    wrong_since: Instant,
    shut_until: Option<Instant>,
    seen: Instant,
}

impl Standing {
    fn new(now: Instant) -> Self {
        Self {
            signed_in: None,
            wrong: 0,
            wrong_since: now,
            shut_until: None,
            seen: now,
        }
    }
}

impl Vm {
    fn wakes_now(&self, limits: &DavLimits, now: Instant) -> f64 {
        let full = f64::from(limits.stranger_wakes_per_hour);
        let back = now.saturating_duration_since(self.at).as_secs_f64() * full / 3600.0;
        (self.wakes + back).min(full)
    }
}

impl Standings {
    pub fn new(limits: &DavLimits) -> Self {
        Self {
            limits: limits.clone(),
            max_addresses: MAX_ADDRESSES,
            inner: Mutex::default(),
        }
    }

    /// Whether `who` has signed in to `vm_id` lately. `Err`: too many wrong passwords, and how long
    /// it stays shut out.
    pub fn known(&self, vm_id: &str, who: AddressKey, now: Instant) -> Result<bool, Duration> {
        let inner = self.inner.lock().unwrap();
        let Some(s) = inner.by_vm.get(vm_id).and_then(|v| v.by_address.get(&who)) else {
            return Ok(false);
        };
        match s.shut_until {
            Some(until) if until > now => Err(until - now),
            _ => Ok(s
                .signed_in
                .is_some_and(|at| now.saturating_duration_since(at) < self.limits.known_for)),
        }
    }

    /// Whether somebody who hasn't signed in may wake the VM. Those who come while it wakes for one
    /// of them do so on the same leave.
    pub(crate) fn stranger_may_wake(&self, vm_id: &str, now: Instant) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let vm = inner.vm(vm_id, &self.limits, now);
        let under_way = |at| now.saturating_duration_since(at) < self.limits.wake;
        if vm.last_wake.is_some_and(under_way) {
            return true;
        }
        let left = vm.wakes_now(&self.limits, now);
        if left < 1.0 {
            return false;
        }
        (vm.wakes, vm.at, vm.last_wake) = (left - 1.0, now, Some(now));
        true
    }

    pub(crate) fn signed_in(&self, vm_id: &str, who: AddressKey, now: Instant) {
        self.note(vm_id, who, now, |s| s.signed_in = Some(now));
    }

    /// `vm_id` refused `times` passwords from `who`. The name must be one the host itself has for
    /// the VM that said so, never one the VM gave.
    pub fn wrong_passwords(&self, vm_id: &str, who: AddressKey, times: u32, now: Instant) {
        self.note(vm_id, who, now, |s| {
            if now.saturating_duration_since(s.wrong_since) >= self.limits.wrong_within {
                s.wrong = 0;
            }
            if s.wrong == 0 {
                s.wrong_since = now;
            }
            s.wrong = s.wrong.saturating_add(times);
            if s.wrong >= self.limits.wrong_passwords {
                s.wrong = 0;
                s.shut_until = Some(now + self.limits.wrong_shut);
                s.signed_in = None;
            }
        });
    }

    fn note(&self, vm_id: &str, who: AddressKey, now: Instant, change: impl FnOnce(&mut Standing)) {
        let mut inner = self.inner.lock().unwrap();
        inner.sweep(&self.limits, now);
        let by_address = &mut inner.vm(vm_id, &self.limits, now).by_address;
        if by_address.len() >= self.max_addresses && !by_address.contains_key(&who) {
            let least = by_address
                .iter()
                .min_by_key(|(_, s)| (s.signed_in.is_some(), s.seen))
                .map(|(who, _)| *who);
            least.map(|who| by_address.remove(&who));
        }
        let s = by_address.entry(who).or_insert_with(|| Standing::new(now));
        s.seen = now;
        change(s);
    }
}

impl Inner {
    fn vm(&mut self, vm_id: &str, limits: &DavLimits, now: Instant) -> &mut Vm {
        // Only of VMs that a mail name leads to, so there are no more than those.
        self.by_vm.entry(vm_id.to_string()).or_insert_with(|| Vm {
            by_address: HashMap::new(),
            wakes: f64::from(limits.stranger_wakes_per_hour),
            at: now,
            last_wake: None,
        })
    }

    /// Forget what no longer changes an answer.
    fn sweep(&mut self, limits: &DavLimits, now: Instant) {
        let ago = |at: Instant| now.saturating_duration_since(at);
        if self.swept.is_some_and(|at| ago(at) < SWEEP_EVERY) {
            return;
        }
        self.swept = Some(now);
        self.by_vm.retain(|_, vm| {
            vm.by_address.retain(|_, s| {
                s.signed_in.is_some_and(|at| ago(at) < limits.known_for)
                    || (s.wrong > 0 && ago(s.wrong_since) < limits.wrong_within)
                    || s.shut_until.is_some_and(|until| until > now)
            });
            !vm.by_address.is_empty()
                || vm.wakes_now(limits, now) < f64::from(limits.stranger_wakes_per_hour)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> AddressKey {
        s.parse::<std::net::IpAddr>().unwrap().into()
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn twenty_wrong_passwords_shut_an_address_out_of_that_vm_alone() {
        let limits = DavLimits::default();
        let (s, now) = (Standings::new(&limits), Instant::now());
        let (a, b) = (at("192.0.2.1"), at("192.0.2.2"));
        s.signed_in("shop.mail", a, now);
        for _ in 0..19 {
            s.wrong_passwords("shop.mail", a, 1, now);
        }
        assert_eq!(s.known("shop.mail", a, now), Ok(true));
        // The window is over: they start again from none.
        let later = now + limits.wrong_within;
        for _ in 0..19 {
            s.wrong_passwords("shop.mail", a, 1, later);
        }
        assert_eq!(s.known("shop.mail", a, later), Ok(true));
        // Signing in between doesn't make guessing free.
        s.signed_in("shop.mail", a, later);
        s.wrong_passwords("shop.mail", a, 1, later);
        assert_eq!(s.known("shop.mail", a, later), Err(limits.wrong_shut));
        assert_eq!(s.known("shop.mail", b, later), Ok(false));
        assert_eq!(s.known("blog.mail", a, later), Ok(false));
        let back = later + limits.wrong_shut;
        assert_eq!(s.known("shop.mail", a, back - SECOND), Err(SECOND));
        assert_eq!(s.known("shop.mail", a, back), Ok(false), "a stranger again");
    }

    #[test]
    fn strangers_wake_a_vm_so_often_and_no_more() {
        let limits = DavLimits::default();
        let (s, now) = (Standings::new(&limits), Instant::now());
        let mut t = now;
        for n in 0..limits.stranger_wakes_per_hour {
            assert!(s.stranger_may_wake("shop.mail", t), "{n}");
            assert!(s.stranger_may_wake("shop.mail", t + SECOND), "the same");
            t += limits.wake;
        }
        assert!(!s.stranger_may_wake("shop.mail", t));
        assert!(s.stranger_may_wake("blog.mail", t));
        assert!(s.stranger_may_wake("shop.mail", now + Duration::from_secs(3600)));
    }

    #[test]
    fn a_crowd_pushes_out_strangers_first_and_the_quiet_are_forgotten() {
        let limits = DavLimits::default();
        let (mut s, now) = (Standings::new(&limits), Instant::now());
        s.max_addresses = 3;
        let friend = at("192.0.2.1");
        s.signed_in("shop.mail", friend, now);
        for i in 2..50 {
            let who = at(&format!("192.0.2.{i}"));
            s.wrong_passwords("shop.mail", who, 1, now + i * SECOND);
        }
        let count = |s: &Standings| {
            let inner = s.inner.lock().unwrap();
            inner
                .by_vm
                .values()
                .map(|v| v.by_address.len())
                .sum::<usize>()
        };
        assert_eq!(count(&s), 3);
        assert_eq!(s.known("shop.mail", friend, now + 60 * SECOND), Ok(true));
        let long = now + limits.known_for;
        assert_eq!(s.known("shop.mail", friend, long), Ok(false));
        s.wrong_passwords("blog.mail", friend, 1, long);
        assert_eq!((count(&s), s.inner.lock().unwrap().by_vm.len()), (1, 1));
    }
}
