//! Who may have a letter on its way into a mail VM now ([`super::mailbox_deliver`]).
//!
//! **A VM may keep a letter waiting for as long as a try lasts, and all of them may be hostile.** So:
//!
//! - Every VM has a *first* place that no other VM's letters can take. There are [`FIRST`] of these,
//!   more than a host has memory for mail VMs that hang together.
//! - Two more for each come out of a small pool of their own: a VM that takes its letters is served
//!   faster, and one that doesn't can only slow down others that also want more than one.
//! - One that was slow has its first place alone, and *rests* after it: its letters hear "busy" at
//!   once, so that they don't hold the edge's slots either. The rest grows only while nothing
//!   arrives: one that is slow but takes its letters is at them half of the time.
//!
//! The edge has the same first and further slots (`inbound/mailbox/slots.rs` in jkbase-mail).

use jkbase_common::mail_inbound::MailboxTarget;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// A place has a piece of its message in memory, not the message.
pub(crate) const FIRST: usize = 32;
pub(crate) const MORE: usize = 6;
/// Of one VM, beside its first.
pub(crate) const MORE_PER_VM: usize = 2;
/// A try that took this long was a slow one: waking a VM and its mail server takes a few seconds.
pub(crate) const SLOW: Duration = Duration::from_secs(20);
const REST_MOST: Duration = Duration::from_secs(300);
/// A slow try is forgotten after this without another, unless a quick one ends it before.
const FORGET: Duration = Duration::from_secs(3600);

/// The last tries of a VM, all of them slow.
struct Slow {
    rests_until: Instant,
    /// How many in a row brought nothing.
    vain: u32,
}

pub(super) struct Places {
    first: Arc<Semaphore>,
    more: Arc<Semaphore>,
    /// One VM's or one mailbox's.
    of: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// By `mbx_id`.
    slow: Mutex<HashMap<String, Slow>>,
}

/// One's places, until it is dropped.
pub(super) struct Place(#[allow(dead_code)] [OwnedSemaphorePermit; 3]);

impl Default for Places {
    fn default() -> Self {
        Self {
            first: Arc::new(Semaphore::new(FIRST)),
            more: Arc::new(Semaphore::new(MORE)),
            of: Mutex::default(),
            slow: Mutex::default(),
        }
    }
}

impl Places {
    fn of(&self, whose: String, most: usize) -> Arc<Semaphore> {
        let mut of = self.of.lock().unwrap();
        // One that nobody holds or waits for is no different from a new one.
        of.retain(|_, s| Arc::strong_count(s) > 1);
        let new = || Arc::new(Semaphore::new(most));
        of.entry(whose).or_insert_with(new).clone()
    }

    /// The mailbox's own first, the shared one last: who waits holds up nobody but those behind it.
    pub(super) async fn take(&self, t: &MailboxTarget) -> Option<Place> {
        let mailbox = self.of(format!("{}|{}", t.mbx_id, t.mailbox_id), 1);
        let mailbox = mailbox.acquire_owned().await.ok()?;
        let first = both(self.of(t.mbx_id.clone(), 1), self.first.clone());
        let more = both(
            self.of(format!("{}|more", t.mbx_id), MORE_PER_VM),
            self.more.clone(),
        );
        let [vm, any] = tokio::select! {
            biased;
            place = first => place?,
            place = more, if !self.is_slow(&t.mbx_id) => place?,
        };
        Some(Place([mailbox, vm, any]))
    }

    fn is_slow(&self, mbx_id: &str) -> bool {
        self.slow.lock().unwrap().contains_key(mbx_id)
    }

    /// It gets no letter now.
    pub(super) fn rests(&self, mbx_id: &str) -> bool {
        let slow = self.slow.lock().unwrap();
        slow.get(mbx_id)
            .is_some_and(|s| Instant::now() < s.rests_until)
    }

    /// A try with this VM is over. A slow one costs a rest as long as itself, and twice as long each
    /// time that no letter was `stored`: whatever a VM does, half of its first place's time is the
    /// most it can waste.
    pub(super) fn took(&self, mbx_id: &str, time: Duration, stored: bool) {
        let now = Instant::now();
        let mut slow = self.slow.lock().unwrap();
        slow.retain(|_, s| now < s.rests_until + FORGET);
        if time < SLOW {
            // Not while it rests: a letter that was on its way beside the slow one.
            if slow.get(mbx_id).is_some_and(|s| now >= s.rests_until) {
                slow.remove(mbx_id);
            }
            return;
        }
        let s = slow.entry(mbx_id.into()).or_insert(Slow {
            rests_until: now,
            vain: 0,
        });
        if stored {
            s.vain = 0;
        }
        // Those that were slow together count once.
        if now >= s.rests_until {
            let rest = time.saturating_mul(1 << s.vain.min(8));
            s.rests_until = now + rest.min(REST_MOST);
            s.vain += u32::from(!stored);
        }
    }
}

async fn both(own: Arc<Semaphore>, shared: Arc<Semaphore>) -> Option<[OwnedSemaphorePermit; 2]> {
    let own = own.acquire_owned().await.ok()?;
    Some([own, shared.acquire_owned().await.ok()?])
}

#[cfg(test)]
#[path = "mailbox_places_tests.rs"]
mod tests;
