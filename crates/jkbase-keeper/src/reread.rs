//! Which parts must be read back again before their year is over: those a listing lacked. What
//! comes back under a lost part's name, version and size may be anything, and only the log of
//! parts read ([`crate::notes::PartLog`]) would vouch for it. So a lost part's entry goes, and no
//! other: reading a whole project again for one part would take days.
//!
//! It goes before anything on disk tells of the loss. A run killed later, or lost notes, then
//! leave nothing that calls the part read.

use crate::notes::Store;
use crate::scan::ref_id;
use jkbase_backup::FileRef;
use std::collections::HashSet;

/// What the log of parts must forget.
#[derive(Debug, Clone, Default)]
pub struct Reread {
    pub parts: HashSet<[u8; 16]>,
    /// The log couldn't be read, so which of its parts are lost isn't known.
    pub all: bool,
}

/// Finds them while the part lists are read.
pub struct Finder {
    store: Store,
    /// A list isn't there. What only it names can't be told apart from what is lost with it, so
    /// all that no other list shows to be there counts as lost.
    list_gone: bool,
    /// The log's parts, once needed. Only these are kept: a hostile record may name any number.
    read: Option<HashSet<[u8; 16]>>,
    there: HashSet<[u8; 16]>,
    found: Reread,
}

impl Finder {
    pub fn new(store: Store, list_gone: bool) -> Self {
        Self {
            store,
            list_gone,
            read: None,
            there: HashSet::new(),
            found: Reread::default(),
        }
    }

    fn read(&mut self) -> &HashSet<[u8; 16]> {
        self.read.get_or_insert_with(|| {
            self.store.parts_read().unwrap_or_else(|_| {
                self.found.all = true;
                HashSet::new()
            })
        })
    }

    /// A list names `part`, and the listing has it or not.
    pub fn see(&mut self, part: &FileRef, listed: bool) {
        if listed && !self.list_gone {
            return;
        }
        let id = ref_id(part);
        if !self.read().contains(&id) {
            return;
        }
        match listed {
            true => self.there.insert(id),
            false => self.found.parts.insert(id),
        };
    }

    pub fn end(mut self) -> Reread {
        if self.list_gone {
            let there = std::mem::take(&mut self.there);
            let lost: Vec<_> = self.read().difference(&there).copied().collect();
            self.found.parts.extend(lost);
        }
        self.found
    }
}
