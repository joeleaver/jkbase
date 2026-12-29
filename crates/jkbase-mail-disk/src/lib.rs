//! Whose a mail VM's disk is, and how its restore stands: the files beside the disk that say so.
//!
//! `restore-disk` writes them, and the mail VM obeys them (P0-MBX-HOST, P0-MBX-RESTORE): both know
//! this, and not each other.

use serde::{Deserialize, Serialize};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::time::UNIX_EPOCH;

pub mod places;
pub mod restore_mark;

/// Which file it is, for as long as it exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIs {
    inode: u64,
    born_unix_ns: u64,
}

impl FileIs {
    /// `None` on a file system that keeps no birth times: then no mark ever holds.
    pub fn of(md: &Metadata) -> Option<Self> {
        let born = md.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
        Some(Self {
            inode: md.ino(),
            born_unix_ns: born.as_nanos().try_into().ok()?,
        })
    }
}
