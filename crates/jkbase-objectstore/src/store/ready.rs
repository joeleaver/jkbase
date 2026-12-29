//! Before a planned restart: every open index left so that its next open needs no repair
//! ([`ready_open_indexes`]; why, and how, in `index::ready`).

use super::shared::{OPEN, Slot};
use crate::index::exit_is_near;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};
use tracing::{error, warn};

/// Indexes written at once: requests still finish meanwhile, on the same disk.
const AT_ONCE: usize = 4;

/// Between two looks at a store that is in use.
const LOOK_AGAIN: Duration = Duration::from_millis(5);

/// How long a store that is being opened is looked at again. Its open leaves the index ready
/// itself, unless it was about to commit when the restart began. A repair takes minutes: no
/// restart waits for one.
const OPENING_WAIT: Duration = Duration::from_millis(250);

/// What [`ready_open_indexes`] got done.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Readied {
    pub ready: usize,
    /// Out of time, failed, or being opened: repaired by the next open, as after a crash.
    pub left: usize,
}

struct Job {
    slot: Slot,
    seen: bool,
    /// Since when every look found it being opened.
    opening_since: Option<Instant>,
}

enum Seen {
    Ready,
    /// Closed or closing, which leaves it ready if the exit lets it end; or its project deleted.
    Closed,
    Failed,
    /// Somebody writes to it.
    Busy,
    Opening,
}

/// The process ends soon, without closing its stores. From here on every write to an index leaves
/// it needing no repair, and each open index gets one such write, begun before `until`. Blocking,
/// but not past `until`; may be called again. What still runs then may be cut off by the exit.
///
/// The indexes are found where every store is, whoever holds it: a server's cache, a sweep, a
/// backup. A store opened from here on finds the restart begun and needs no looking after.
///
/// **No tenant keeps another's from its turn.** They go in the order of a map keyed at random per
/// process, which nobody can choose a place in. One in use never holds up the few threads: it goes
/// to the end of the queue, and whoever writes to it without pause makes it ready himself.
pub fn ready_open_indexes(until: Instant) -> Readied {
    exit_is_near();
    let slots: VecDeque<Job> = {
        let open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
        let job = |slot: &Slot| Job {
            slot: slot.clone(),
            seen: false,
            opening_since: None,
        };
        open.values().map(job).collect()
    };
    let mut out = Readied {
        ready: 0,
        left: slots.len(),
    };
    let threads = AT_ONCE.min(slots.len());
    let queue = Arc::new(Mutex::new(slots));
    let (say, done) = channel();
    for _ in 0..threads {
        let (queue, say) = (queue.clone(), say.clone());
        // Threads of its own: requests may have taken all of the runtime's.
        let spawned = std::thread::Builder::new()
            .name("index-ready".into())
            .spawn(move || work(&queue, until, &say));
        if let Err(e) = spawned {
            warn!(error = %e, "no thread to make storage indexes ready");
        }
    }
    drop(say);
    // Not joined: one may hang on its disk.
    while let Ok(seen) = done.recv_timeout(until.saturating_duration_since(Instant::now())) {
        match seen {
            Seen::Ready => {
                out.ready += 1;
                out.left -= 1;
            }
            Seen::Closed => out.left -= 1,
            Seen::Failed | Seen::Busy | Seen::Opening => {}
        }
    }
    out
}

fn work(queue: &Mutex<VecDeque<Job>>, until: Instant, say: &Sender<Seen>) {
    let queue = || queue.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        let Some(mut job) = queue().pop_front() else {
            return;
        };
        if job.seen {
            std::thread::sleep(LOOK_AGAIN);
        }
        let now = Instant::now();
        if now >= until {
            return;
        }
        // One index that panics takes no other's thread.
        let seen = catch_unwind(AssertUnwindSafe(|| look(&job.slot))).unwrap_or_else(|_| {
            error!("making a storage index ready panicked");
            Seen::Failed
        });
        job.seen = true;
        let again = match seen {
            Seen::Busy => {
                job.opening_since = None;
                true
            }
            Seen::Opening => now - *job.opening_since.get_or_insert(now) < OPENING_WAIT,
            Seen::Ready | Seen::Closed | Seen::Failed => false,
        };
        if again {
            queue().push_back(job);
        } else {
            let _ = say.send(seen);
        }
    }
}

/// Make the slot's index ready if nobody is in the way. Waits for no lock but redb's own, which a
/// writer holds only with the permit.
fn look(slot: &Slot) -> Seen {
    let found = match slot.try_lock() {
        Ok(store) => store.upgrade(),
        Err(TryLockError::Poisoned(p)) => p.into_inner().upgrade(),
        Err(TryLockError::WouldBlock) => return Seen::Opening,
    };
    let Some(store) = found.filter(|s| s.is_current()) else {
        return Seen::Closed;
    };
    if store.index.is_ready() {
        return Seen::Ready;
    }
    let Ok(_permit) = store.write_permit.try_acquire() else {
        return Seen::Busy;
    };
    match store.index.make_ready() {
        Ok(()) => Seen::Ready,
        Err(e) => {
            let root = store.index_path.parent().and_then(|r| r.file_name());
            let project = root.unwrap_or_default().to_string_lossy();
            warn!(%project, error = %e, "storage index not made ready: its next open repairs it");
            Seen::Failed
        }
    }
}
