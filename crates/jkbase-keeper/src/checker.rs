//! What opens a copy and says whether it is one. A tenant wrote these bytes, so nothing here or
//! in the keeper's own process may parse them: the real checker
//! ([`crate::vm::VmChecker`]) does so inside a throwaway microVM.
//!
//! **What the keeper has done before it asks:** the record is valid; every file it names, its
//! part lists and the parts in them, is at the provider in exactly the named version and size;
//! no file is named twice; and the main file, plus every part not read back within a year, was
//! downloaded, matched its hashes and opened with its key. A copy failing any of that is bad and
//! never gets here.
//!
//! **What is left for the checker:**
//! - a database's tar opens in the engine that would restore it, and reads whole; a disk passes a
//!   file-system check; the control store opens as one and could move to a new host;
//! - a files index parses, in one of [`jkbase_backup::record::INDEX_LAYOUTS`], holds
//!   [`CopyFiles::index_seq`], and names no local segment without a part listed with the same facts and no
//!   remote (slow-tier) segment as a part (jkbase_backup::record, module docs);
//! - a mail VM's disk passes as a disk, its store's log has lost nothing that was synced, and the
//!   mail server serves every letter's entry and the bodies asked for ([`CopyFiles::full`]).

use async_trait::async_trait;
use jkbase_backup::ItemKind;
pub use jkbase_common::copy_check::Good;
use jkbase_seal::ObjectId;
use std::path::Path;
use std::time::Duration;

/// What a copy claims to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CopyKind {
    ControlStore,
    Item(ItemKind),
}

/// One part a copy names, already read back: its bytes are what the record says, and which
/// segment or message they are is for the index or tree to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub id: ObjectId,
    /// The digest of what its list says of it ([`jkbase_common::copy_check::PartFacts`]): the
    /// index must say the same.
    pub facts: [u8; 32],
}

/// A decrypted copy on local disk. The files are the checker's to read, never to write, but for the
/// image of an app's or a mail VM's disk, which its check changes; the keeper removes them once it answers.
#[derive(Debug, Clone, Copy)]
pub struct CopyFiles<'a> {
    pub kind: CopyKind,
    /// The main file: database tar, disk image, index or control store.
    pub main: &'a Path,
    /// Every part, sorted by id. Empty for kinds that have none.
    pub parts: &'a [Part],
    /// What a files index must hold as its sequence number; `None` for every other kind.
    pub index_seq: Option<u64>,
    /// Of a mail copy: read every letter's body, not some. Nothing to other kinds.
    pub full: bool,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Good(Good),
    /// The copy itself is at fault, and would be again. A short reason; the keeper strips it to
    /// plain text, as it may quote hostile bytes.
    Bad(String),
    /// The check couldn't be finished (no microVM, no memory, out of time), or this checker
    /// doesn't know the copy's kind or index layout (a newer server's): says nothing about the
    /// copy, is never recorded as good or bad, is told to a person, and is tried again.
    CouldNotTell(String),
    /// As [`Self::CouldNotTell`]: the check was still going when its own time was up. Of one that
    /// read everything, one that reads less may end.
    TookTooLong(String),
}

#[async_trait]
pub trait Checker: Send + Sync {
    /// Whether it can check copies of `kind` at all. One it can't is never downloaded for it,
    /// gets no verdict, and a person is told every day.
    fn knows(&self, _kind: CopyKind) -> bool {
        true
    }

    /// Look at one copy, within about `limit`. Called for one copy at a time.
    async fn check(&self, copy: CopyFiles<'_>, limit: Duration) -> Outcome;
}
