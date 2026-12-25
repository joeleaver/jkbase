//! Managed mailboxes: which lost letters a project's owner still has to be told of. A letter can be
//! found again at any time ([`Store::found_mailbox_copy`]), and is then not to be told of: before
//! its notice goes, or if that comes back.
//!
//! Every lost letter of a project has a number, which its record keeps, and they are kept here as
//! runs of numbers, not one by one: a mail server that loses thousands makes few.

use serde::{Deserialize, Serialize};

/// The numbers `first..=last`, `left` of them still lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Run {
    first: u64,
    last: u64,
    left: u64,
    /// The notice that is still to be sent tells of it.
    #[serde(default)]
    noticed: bool,
}

/// Those not told of, in order.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Untold {
    /// The last number given.
    #[serde(default)]
    last: u64,
    #[serde(default)]
    runs: Vec<Run>,
}

/// Take the letter `n` out of `runs`. `false`: it isn't in them.
pub(super) fn found(runs: &mut Vec<Run>, n: u64) -> bool {
    let Some(i) = runs.iter().position(|r| (r.first..=r.last).contains(&n)) else {
        return false;
    };
    runs[i].left = runs[i].left.saturating_sub(1);
    if runs[i].left == 0 {
        runs.remove(i);
    }
    true
}

impl Untold {
    /// One more is lost: its number.
    pub(super) fn add(&mut self) -> u64 {
        self.last += 1;
        let n = self.last;
        match self.runs.last_mut() {
            Some(r) if !r.noticed && r.last + 1 == n => (r.last, r.left) = (n, r.left + 1),
            _ => self.runs.push(Run {
                first: n,
                last: n,
                left: 1,
                noticed: false,
            }),
        }
        n
    }

    pub(super) fn found(&mut self, n: u64) -> bool {
        found(&mut self.runs, n)
    }

    pub(super) fn count(&self) -> u64 {
        self.runs.iter().map(|r| r.left).sum()
    }

    /// What the notice that is still to be sent tells of: fewer than it says, if some were found
    /// since.
    pub(super) fn noticed(&self) -> u64 {
        let noticed = self.runs.iter().filter(|r| r.noticed);
        noticed.map(|r| r.left).sum()
    }

    /// A notice is made, in place of any before it, and tells of all.
    pub(super) fn notice(&mut self) {
        let mut runs: Vec<Run> = Vec::new();
        for mut r in self.runs.drain(..) {
            r.noticed = true;
            match runs.last_mut() {
                Some(l) if l.last + 1 == r.first => (l.last, l.left) = (r.last, l.left + r.left),
                _ => runs.push(r),
            }
        }
        self.runs = runs;
    }

    /// That notice went.
    pub(super) fn told(&mut self) -> Vec<Run> {
        self.runs.extract_if(.., |r| r.noticed).collect()
    }

    /// The notice that told of them came back.
    pub(super) fn untell(&mut self, runs: Vec<Run>) {
        self.runs.extend(runs.into_iter().map(|r| Run {
            noticed: false,
            ..r
        }));
        self.runs.sort_by_key(|r| r.first);
    }
}
