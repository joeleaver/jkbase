//! What the buckets hold, as the rules see it: every version with its lock, every copy with the
//! files it names. Plain data, no I/O, so any situation can be written down in a test.
//!
//! **Size.** About a million files, named by up to 30 nights of copies: a file is one
//! [`FileVersion`] (under 100 bytes with its version id), and whatever names it holds a `u32`.
//! A part list is held once however many copies name it. No key is ever in here; a check reads
//! the record again.

use crate::checker::CopyKind;
use jkbase_backup::report::{CopyName, Subject};
use jkbase_backup::{ItemId, OwnerId};
use jkbase_seal::ObjectId;

pub const DAY: u64 = 86_400;
/// How far two clocks may disagree before nothing irreversible is done on either's word.
pub const CLOCK_SLACK: u64 = 600;

/// Which bucket a version is in. The bucket decides how long a copy stays, not what its record
/// claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Side {
    Nightly,
    Hourly,
}

impl Side {
    /// The bucket's default lock, and how long a copy in it is kept after its upload.
    pub const fn days(self) -> u64 {
        match self {
            Side::Nightly => 30,
            Side::Hourly => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Lock {
    /// 0 without one.
    pub until: u64,
    /// Compliance mode: nobody can lift it. A lock of any other kind doesn't protect.
    pub compliance: bool,
}

impl Lock {
    /// Of something that can't be asked about: taken as one that never ends.
    pub const UNKNOWN: Self = Self {
        until: u64::MAX,
        compliance: false,
    };
}

/// One listed version, whatever it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub version: Box<str>,
    pub uploaded: u64,
    pub size: u64,
    pub lock: Lock,
}

/// One version of `o/<id>`.
#[derive(Debug, Clone)]
pub struct FileVersion {
    pub side: Side,
    pub id: ObjectId,
    pub at: Listed,
    /// Deleted this run.
    pub gone: bool,
}

/// One copy: a record version, or a control-store version.
#[derive(Debug, Clone)]
pub struct CopyView {
    pub side: Side,
    pub name: CopyName,
    pub at: Listed,
    pub subject: Subject,
    pub kind: CopyKind,
    /// Whose it is, if its record says.
    pub owner: Option<OwnerId>,
    /// Its record claims another schedule than its bucket's: no honest server does that. Never
    /// checked, extended or good; what it names is safe until it goes.
    pub misplaced: bool,
    /// Its main file, in [`Inventory::files`]. `None` for a control-store copy (it is its own),
    /// and if missing.
    pub main: Option<u32>,
    /// Every file its record names itself, main and part lists included.
    pub files: Vec<u32>,
    /// The part lists it names, in [`Inventory::lists`].
    pub lists: Vec<u32>,
    /// Files its record names that aren't listed at that version and size.
    pub missing: u32,
    /// It may have arrived after the files were listed, so what it names may be newer than the
    /// listing: nothing is "missing" yet, and it isn't checked this run.
    pub late: bool,
    /// A person gave it up (`discard_records`): a fault of its own blocks nothing. It is kept,
    /// and protects what it is seen to name, like any other.
    pub discarded: bool,
    /// Of a kind this keeper can't check: no verdict will come of waiting.
    pub uncheckable: bool,
    pub gone: bool,
}

/// One part list, expanded.
#[derive(Debug, Clone)]
pub struct ListView {
    pub files: Vec<u32>,
    pub missing: u32,
    pub state: ListState,
}

/// Whether a part list could be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListState {
    Read,
    /// Read, though the listing that should show it doesn't: so that isn't whole.
    Unlisted,
    /// Nobody can say what is in it: the provider wouldn't serve it, or the copies name more
    /// files than fit in memory. Says nothing about the copy.
    Unfetched(String),
    /// It isn't there, or its bytes aren't the ones its record names, or the record's key
    /// doesn't open it. No program can ever restore from it.
    Damaged(String),
    /// Its bytes are what its writer meant, and still no list this program knows: maybe a newer
    /// server's, and then what it names matters.
    Unknown(String),
}

impl ListView {
    /// Why it can't be read, if so.
    pub fn bad(&self) -> Option<&str> {
        match &self.state {
            ListState::Damaged(why) | ListState::Unknown(why) => Some(why),
            ListState::Read | ListState::Unlisted | ListState::Unfetched(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NoteView {
    pub key: String,
    pub at: Listed,
    pub item: ItemId,
    pub gone: bool,
}

/// A record or note nobody could open: what it names is unknown, so nothing may be deleted
/// until a person lists it in `discard_records`.
#[derive(Debug, Clone)]
pub struct Unreadable {
    pub side: Side,
    pub key: String,
    pub at: Listed,
    pub why: String,
    pub discarded: bool,
    /// The provider wouldn't serve it, so it may be a sound copy's: given up or not, it stays.
    pub unfetched: bool,
    pub gone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub side: Side,
    pub key: String,
    pub version: String,
}

#[derive(Debug, Clone, Default)]
pub struct Inventory {
    /// Sorted by [`FileVersion::key`].
    pub files: Vec<FileVersion>,
    pub copies: Vec<CopyView>,
    pub lists: Vec<ListView>,
    /// Nightly bucket only: a retire note anywhere else isn't one.
    pub notes: Vec<NoteView>,
    pub unreadable: Vec<Unreadable>,
    pub markers: Vec<Marker>,
    /// Names no program of ours writes, each with its version: left alone, and reported unless
    /// the operator expects the name.
    pub strangers: Vec<(String, String)>,
    /// What couldn't be read. Any at all, and nothing is deleted.
    pub gaps: Vec<String>,
    /// Records and notes among the gaps: listed, and the provider wouldn't serve them.
    pub unfetched: Vec<CopyName>,
    /// Files that were gone and must be read again; empty until [`crate::reread::find`].
    pub reread: crate::reread::Reread,
    /// Whether every file of the nightly bucket was listed, so that absent means gone.
    pub nightly_listed: bool,
    /// The same of the hourly bucket; true if there is none.
    pub hourly_listed: bool,
}

impl FileVersion {
    pub fn key(&self) -> (Side, &[u8; 16], &str) {
        (self.side, self.id.as_bytes(), &self.at.version)
    }
}

impl Inventory {
    /// Whether all there is was seen, but for what a person has given up.
    pub fn whole(&self) -> bool {
        let unfetched = |l: &u32| {
            let state = &self.lists[*l as usize].state;
            matches!(state, ListState::Unfetched(_))
        };
        let mut copies = self.copies.iter().filter(|c| !c.discarded && !c.gone);
        self.gaps.is_empty()
            && self.nightly_listed
            && !copies.any(|c| c.lists.iter().any(unfetched))
    }

    /// The file `(id, version)` in `side`, if listed there.
    pub fn find(&self, side: Side, id: &ObjectId, version: &str) -> Option<u32> {
        self.files
            .binary_search_by(|f| f.key().cmp(&(side, id.as_bytes(), version)))
            .ok()
            .map(|i| i as u32)
    }

    /// Every file `c` names, lists expanded. May repeat one.
    pub fn named_by<'a>(&'a self, c: &'a CopyView) -> impl Iterator<Item = u32> + 'a {
        let in_lists = c.lists.iter().flat_map(|l| &self.lists[*l as usize].files);
        c.files.iter().chain(in_lists).copied()
    }

    /// Why the listing alone shows `c` isn't whole: a file it names isn't there, or a part list
    /// of its own can't be read.
    pub fn fault(&self, c: &CopyView) -> Option<String> {
        let lists = || c.lists.iter().map(|l| &self.lists[*l as usize]);
        if c.misplaced {
            return Some("its record is for the other bucket".into());
        }
        let missing = c.missing + lists().map(|l| l.missing).sum::<u32>();
        if missing > 0 {
            return Some(format!("{missing} of the files it names aren't there"));
        }
        lists().find_map(|l| Some(format!("a part list can't be read: {}", l.bad()?)))
    }
}

/// Printable ASCII and not too long: it may quote names a hostile server made up.
pub fn plain(s: &str) -> String {
    let c = s.chars().take(jkbase_backup::report::MAX_LINE);
    c.map(|c| if (' '..='~').contains(&c) { c } else { '?' })
        .collect()
}

/// A version as reports of deletions name it: [`plain`], and two never alike, as a later run
/// looks for it by this name.
pub fn label(name: &str, version: &str) -> String {
    let whole = at(name, version);
    if whole.len() <= jkbase_backup::report::MAX_LINE {
        return plain(&whole);
    }
    let hash = crate::notes::short_hash(&[whole.as_bytes()]);
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let room = jkbase_backup::report::MAX_LINE - 40;
    let start: String = whole.chars().take(room).collect();
    format!("{}... {hex}", plain(&start))
}

/// `name@version`: how a copy is written in notes, logs and `discard_records`.
pub fn at(name: &str, version: &str) -> String {
    format!("{name}@{version}")
}
