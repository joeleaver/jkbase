//! How long a VM that is to sleep may leave its flush unconfirmed.
//!
//! What a guest hasn't written to its disk is lost unless its RAM is kept, so an idle VM sleeps only once
//! its agent says that everything is written out. But the guest writes that answer, or none: it gets so
//! many tries and so much time, then a last one, and sleeps whatever it says. It never decides whether.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// After that many unconfirmed flushes the next is the last.
const MOST: u32 = 3;
/// So it is this long after the first of them.
const WITHIN: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy)]
struct Tries {
    /// The VM's [incarnation](crate::platform::Incarnations): a VM that starts has no tries behind it, and
    /// nobody has to remember to say so.
    of: u64,
    first: Instant,
    count: u32,
}

/// The unconfirmed flushes of the VMs that run. A confirmed one or the VM's end forgets them, and nothing
/// else: a visitor doesn't, or a guest could start over for ever with its own traffic.
#[derive(Default)]
pub(crate) struct FlushTries(HashMap<String, Tries>);

impl FlushTries {
    /// Another one of `id`'s. `runs`: whether a VM id still has this incarnation; the tries of any other
    /// are forgotten.
    pub(crate) fn failed(
        &mut self,
        id: &str,
        of: u64,
        now: Instant,
        runs: impl Fn(&str, u64) -> bool,
    ) {
        self.0.retain(|id, t| runs(id, t.of));
        let new = Tries {
            of,
            first: now,
            count: 0,
        };
        self.0.entry(id.to_string()).or_insert(new).count += 1;
    }

    pub(crate) fn forget(&mut self, id: &str) {
        self.0.remove(id);
    }

    pub(crate) fn count(&self, id: &str, of: Option<u64>) -> u32 {
        self.of(id, of).map_or(0, |t| t.count)
    }

    /// Whether the next flush is the last one.
    pub(crate) fn run_out(&self, id: &str, of: u64, now: Instant) -> bool {
        self.of(id, Some(of))
            .is_some_and(|t| t.count >= MOST || now.duration_since(t.first) >= WITHIN)
    }

    fn of(&self, id: &str, of: Option<u64>) -> Option<&Tries> {
        self.0.get(id).filter(|t| Some(t.of) == of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_tries_or_a_quarter_of_an_hour() {
        let (mut tries, now) = (FlushTries::default(), Instant::now());
        let failed = |tries: &mut FlushTries, of, at| tries.failed("a", of, at, |_, t| t == of);
        let (soon, late) = (now + WITHIN - Duration::from_secs(1), now + WITHIN);
        assert!(!tries.run_out("a", 1, late), "never tried");
        failed(&mut tries, 1, now);
        failed(&mut tries, 1, soon);
        assert!(!tries.run_out("a", 1, soon));
        assert!(tries.run_out("a", 1, late), "since the first, not the last");
        failed(&mut tries, 1, soon);
        assert!(tries.run_out("a", 1, soon));
        assert!(!tries.run_out("b", 1, late), "another's");
        // The same VM id, started anew.
        assert!(!tries.run_out("a", 2, late));
        let count = |tries: &FlushTries, of| tries.count("a", Some(of));
        assert_eq!((count(&tries, 1), count(&tries, 2)), (3, 0));
        failed(&mut tries, 2, late);
        assert_eq!(count(&tries, 2), 1);
        assert!(!tries.run_out("a", 2, late), "its own first");
        tries.forget("a");
        assert_eq!(count(&tries, 2), 0);
    }
}
