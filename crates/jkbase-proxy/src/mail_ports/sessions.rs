//! The live mail sessions, by **mail VM id**.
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
    cut: CancellationToken,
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
        let mut inner = self.inner.lock().unwrap();
        if let Some(live) = inner.by_vm.get(vm_id) {
            if live.values().filter(|e| e.from == from).count() >= per_address {
                return Err(NoSlot::Address);
            }
            if live.len() >= per_vm {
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

    /// Live sessions of the VM: above 0 it stays awake.
    pub fn conn_count(&self, vm_id: &str) -> usize {
        let inner = self.inner.lock().unwrap();
        inner.by_vm.get(vm_id).map_or(0, HashMap::len)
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
