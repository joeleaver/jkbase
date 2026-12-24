//! What must be read back again before a copy naming it is called good: files a whole listing
//! lacked. What comes back under a lost file's name, version and size may be anything, and the
//! log of files read ([`crate::notes::PartLog`]) and the verdicts from before vouch for it.
//!
//! So the loss is marked in that log, by the file alone: which copies name it needn't be known
//! that day, as their records and part lists may be gone or unreadable too. The mark stays until
//! the file is read. Once a listing has a marked file, each copy seen to name it is told bad until
//! a check ([`crate::losses::distrust`]).
//!
//! The mark comes before anything on disk tells of the loss: a run killed later, or lost notes,
//! leave it.

use crate::checker::CopyKind;
use crate::notes::{Store, short_hash};
use crate::view::{CopyView, Inventory, ListState, Side};
use anyhow::Result;
use jkbase_backup::{FileRef, names};
use std::collections::HashSet;

/// One version of a file in 16 bytes; in another size it is another.
type Id = [u8; 16];

/// Files that were gone and haven't been read since.
#[derive(Debug, Clone, Default)]
pub struct Reread {
    marked: HashSet<Id>,
    /// Those listed again, in [`Inventory::files`].
    back: HashSet<u32>,
}

fn id(key: &str, version: &str, size: u64) -> Id {
    short_hash(&[key.as_bytes(), version.as_bytes(), &size.to_le_bytes()])
}

pub fn part_id(p: &FileRef) -> Id {
    id(&names::object(&p.id), &p.version_id, p.sealed_size)
}

/// The main file of `c`, which every check for a verdict reads. A control-store copy is its own.
pub fn main_id(inv: &Inventory, c: &CopyView) -> Option<Id> {
    match c.kind {
        CopyKind::ControlStore => Some(id(&c.name.record, &c.name.version_id, c.at.size)),
        CopyKind::Item(_) => c.main.map(|i| listed_id(inv, i)),
    }
}

fn listed_id(inv: &Inventory, i: u32) -> Id {
    let f = &inv.files[i as usize];
    id(&names::object(&f.id), &f.at.version, f.at.size)
}

/// Mark what this listing lacks, if it is whole, and say what is marked. `now`: if it can be
/// relied on. Also why the log had to go, if it had.
pub fn find(
    store: &Store,
    inv: &Inventory,
    now: Option<u64>,
) -> Result<(Reread, Option<std::io::Error>)> {
    let nightly = (0..inv.files.len() as u32)
        .filter(|i| inv.files[*i as usize].side == Side::Nightly)
        .map(|i| (i, listed_id(inv, i)));
    let there = inv.nightly_listed.then(|| {
        let control = inv.copies.iter().filter(|c| c.side == Side::Nightly);
        let control = control.filter(|c| c.kind == CopyKind::ControlStore);
        let control = control.filter_map(|c| main_id(inv, c));
        nightly.clone().map(|(_, id)| id).chain(control).collect()
    });
    let (marked, removed) = store.mark_lost(there.as_ref(), now)?;
    let back = match marked.is_empty() {
        true => HashSet::new(),
        false => nightly
            .filter(|(_, id)| marked.contains(id))
            .map(|(i, _)| i)
            .collect(),
    };
    Ok((Reread { marked, back }, removed))
}

impl Reread {
    /// Whether `c` names a file that is back and hasn't been read since.
    pub fn concerns(&self, inv: &Inventory, c: &CopyView) -> bool {
        if self.marked.is_empty() {
            return false;
        }
        match c.kind {
            CopyKind::ControlStore => main_id(inv, c).is_some_and(|id| self.marked.contains(&id)),
            CopyKind::Item(_) => inv.named_by(c).any(|f| self.back.contains(&f)),
        }
    }

    /// Whether it may, as a list of its own couldn't be fetched.
    pub fn may_concern(&self, inv: &Inventory, c: &CopyView) -> bool {
        let mut lists = c.lists.iter().map(|l| &inv.lists[*l as usize].state);
        !self.marked.is_empty() && lists.any(|s| matches!(s, ListState::Unfetched(_)))
    }
}
