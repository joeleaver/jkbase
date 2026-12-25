//! The live mail sessions and calendar requests, by **mail VM id**.
//!
//! Its own registry, beside the database relays' and the L4 flows', which count per project: a
//! mail client must hold the mail VM awake and nothing else, and nothing else must hold it.

use super::AddressKey;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct MailSessions {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    next: u64,
    by_vm: HashMap<String, HashMap<u64, Entry>>,
}

struct Entry {
    from: AddressKey,
    kind: Kind,
    /// It keeps the VM awake.
    holds: bool,
    cut: CancellationToken,
}

/// Counted apart: each kind has caps of its own, and neither takes the other's place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A connection to one of the mail ports.
    Session,
    /// A calendar or contacts request.
    Request,
}

/// Why there is no slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoSlot {
    /// This address has its share of the VM's sessions.
    Address,
    /// The VM has all it may have.
    Vm,
}

impl MailSessions {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// A slot on `vm_id`, counted and taken under one lock. Take it BEFORE the wake: from here on
    /// the VM isn't put to sleep and [`Self::cut_vm`] reaches the session.
    pub fn open(
        self: &Arc<Self>,
        vm_id: &str,
        from: AddressKey,
        per_address: usize,
        per_vm: usize,
    ) -> Result<MailSession, NoSlot> {
        self.take(vm_id, from, Kind::Session, (per_address, per_vm), true)
    }

    /// The same for one calendar or contacts request. It keeps the VM awake only if it `holds`, or
    /// once [`MailSession::hold`] says so.
    pub fn open_request(
        self: &Arc<Self>,
        vm_id: &str,
        from: AddressKey,
        per_address: usize,
        per_vm: usize,
        holds: bool,
    ) -> Result<MailSession, NoSlot> {
        self.take(vm_id, from, Kind::Request, (per_address, per_vm), holds)
    }

    fn take(
        self: &Arc<Self>,
        vm_id: &str,
        from: AddressKey,
        kind: Kind,
        (per_address, per_vm): (usize, usize),
        holds: bool,
    ) -> Result<MailSession, NoSlot> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(live) = inner.by_vm.get(vm_id) {
            let same = || live.values().filter(|e| e.kind == kind);
            if same().filter(|e| e.from == from).count() >= per_address {
                return Err(NoSlot::Address);
            }
            if same().count() >= per_vm {
                return Err(NoSlot::Vm);
            }
        }
        let id = inner.next;
        inner.next += 1;
        let cut = CancellationToken::new();
        inner.by_vm.entry(vm_id.to_string()).or_default().insert(
            id,
            Entry {
                from,
                kind,
                holds,
                cut: cut.clone(),
            },
        );
        Ok(MailSession {
            registry: self.clone(),
            vm_id: vm_id.to_string(),
            id,
            cut,
        })
    }

    /// What keeps the VM awake: above 0 it isn't put to sleep.
    pub fn conn_count(&self, vm_id: &str) -> usize {
        let inner = self.inner.lock().unwrap();
        let live = inner.by_vm.get(vm_id);
        live.map_or(0, |live| live.values().filter(|e| e.holds).count())
    }

    /// End every session of the VM now: an app password was revoked, mail was closed or deleted.
    /// Do that first, then call this: a session that asked before is registered and cut, one that
    /// asks after is refused. Returns how many were told.
    pub fn cut_vm(&self, vm_id: &str) -> usize {
        let inner = self.inner.lock().unwrap();
        let Some(live) = inner.by_vm.get(vm_id) else {
            return 0;
        };
        live.values().for_each(|e| e.cut.cancel());
        live.len()
    }
}

/// One session's slot, given back on drop.
pub struct MailSession {
    registry: Arc<MailSessions>,
    vm_id: String,
    id: u64,
    /// Cancelled when the session must end.
    pub cut: CancellationToken,
}

impl MailSession {
    /// From now on it keeps the VM awake.
    pub fn hold(&self) {
        let mut inner = self.registry.inner.lock().unwrap();
        let live = inner.by_vm.get_mut(&self.vm_id);
        if let Some(entry) = live.and_then(|live| live.get_mut(&self.id)) {
            entry.holds = true;
        }
    }
}

impl Drop for MailSession {
    fn drop(&mut self) {
        let mut inner = self.registry.inner.lock().unwrap();
        if let Some(live) = inner.by_vm.get_mut(&self.vm_id) {
            live.remove(&self.id);
            if live.is_empty() {
                inner.by_vm.remove(&self.vm_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from(s: &str) -> AddressKey {
        s.parse::<std::net::IpAddr>().unwrap().into()
    }

    #[test]
    fn slots_are_counted_per_vm_and_per_address_on_it() {
        let r = MailSessions::new();
        let (a, b, c) = (from("192.0.2.1"), from("192.0.2.2"), from("192.0.2.3"));
        let first = r.open("shop.mail", a, 2, 3).unwrap();
        let _second = r.open("shop.mail", a, 2, 3).unwrap();
        assert_eq!(r.open("shop.mail", a, 2, 3).err(), Some(NoSlot::Address));
        let _other = r.open("shop.mail", b, 2, 3).unwrap();
        assert_eq!(r.open("shop.mail", c, 2, 3).err(), Some(NoSlot::Vm));
        // Another project's VM has its own, for the same address too.
        let _elsewhere = r.open("blog.mail", a, 2, 3).unwrap();
        assert_eq!(
            (r.conn_count("shop.mail"), r.conn_count("blog.mail")),
            (3, 1)
        );
        assert_eq!((r.conn_count("shop"), r.conn_count("shop.db")), (0, 0));
        drop(first);
        assert!(r.open("shop.mail", c, 2, 3).is_ok());
    }

    #[test]
    fn requests_have_caps_of_their_own_and_hold_the_vm_once_let_in() {
        let r = MailSessions::new();
        let a = from("192.0.2.1");
        let _session = r.open("shop.mail", a, 1, 1).unwrap();
        let stranger = r.open_request("shop.mail", a, 2, 9, false).unwrap();
        let _known = r.open_request("shop.mail", a, 2, 9, true).unwrap();
        let third = r.open_request("shop.mail", a, 2, 9, true);
        assert_eq!(third.err(), Some(NoSlot::Address));
        assert_eq!(r.conn_count("shop.mail"), 2);
        stranger.hold();
        assert_eq!(r.conn_count("shop.mail"), 3);
        // Held or not, a cut reaches it.
        let other = r.open_request("blog.mail", a, 2, 9, false).unwrap();
        assert_eq!((r.conn_count("blog.mail"), r.cut_vm("blog.mail")), (0, 1));
        assert!(other.cut.is_cancelled());
    }

    #[test]
    fn a_cut_reaches_that_vm_alone_and_the_last_session_leaves_nothing() {
        let r = MailSessions::new();
        let one = r.open("shop.mail", from("192.0.2.1"), 9, 9).unwrap();
        let two = r.open("blog.mail", from("192.0.2.1"), 9, 9).unwrap();
        assert_eq!((r.cut_vm("shop.mail"), r.cut_vm("shop")), (1, 0));
        assert!(one.cut.is_cancelled() && !two.cut.is_cancelled());
        drop((one, two));
        assert!(r.inner.lock().unwrap().by_vm.is_empty());
    }
}
