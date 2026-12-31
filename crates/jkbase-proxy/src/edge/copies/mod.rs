//! Compressed copies of static files (static-edge design, Part A, "Compression").
//!
//! - [`maker`] makes them in the background, one file at a time, for the projects the edge serves;
//! - [`child`] is the process that reads a tenant's bytes for it, with nothing else in reach;
//! - [`tree`] lists the files of a deployment worth compressing;
//! - here is what serving needs: which copies a file has, and opening one.
//!
//! What is on disk, and how it is laid out: [`jkbase_common::static_copies`].

pub(crate) mod child;
mod child_run;
pub(crate) mod maker;
mod sandbox;
mod tree;

use super::beneath::{self, Entry};
use jkbase_common::static_copies::{self, Index, PathKey, Record, TreeId};
use jkbase_routing::encoding::Encoding;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::{Arc, Mutex, PoisonError};

/// A copy's file name.
fn copy_name(content: &static_copies::Hash, encoding: Encoding) -> String {
    format!("{}.{}", hex(content), encoding.suffix())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn size_of(record: &Record, encoding: Encoding) -> u64 {
    match encoding {
        Encoding::Brotli => record.brotli,
        Encoding::Gzip => record.gzip,
    }
}

/// The index of `version` (`v<N>`) in the copies folder `dir`, if it is whole and about `tree`.
fn read_index(dir: BorrowedFd<'_>, version: &str, tree: TreeId) -> Option<Index> {
    let name = static_copies::index_name(version);
    let max = static_copies::MAX_INDEX_BYTES;
    let bytes = beneath::read_small(dir, &name, max).ok()??;
    Index::from_bytes(&bytes).filter(|i| i.tree == tree)
}

/// Most bytes the indexes kept in memory may weigh together, and what each weighs at least.
const MAX_WEIGHT: usize = 32 * 1024 * 1024;
const ENTRY_WEIGHT: usize = 4 * 1024;

struct Known {
    /// The index file it was read from. The maker replaces the file as it gets on.
    from: TreeId,
    index: Arc<Index>,
    weight: usize,
    used: u64,
}

/// The indexes the edge read last, by deployment id, the longest unused going first.
#[derive(Default)]
pub(crate) struct IndexCache(Mutex<Inner>);

#[derive(Default)]
struct Inner {
    known: HashMap<String, Known>,
    weight: usize,
    clock: u64,
}

impl IndexCache {
    fn get(&self, deployment: &str, from: TreeId) -> Option<Arc<Index>> {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clock += 1;
        let now = inner.clock;
        let known = inner.known.get_mut(deployment)?;
        known.used = now;
        (known.from == from).then(|| known.index.clone())
    }

    fn put(&self, deployment: &str, from: TreeId, index: Arc<Index>, bytes: usize) {
        let mut inner = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let inner = &mut *inner;
        inner.clock += 1;
        let entry = Known {
            from,
            index,
            weight: ENTRY_WEIGHT + bytes,
            used: inner.clock,
        };
        inner.weight += entry.weight;
        if let Some(old) = inner.known.insert(deployment.to_string(), entry) {
            inner.weight -= old.weight;
        }
        while inner.weight > MAX_WEIGHT {
            let oldest = (inner.known.iter()).min_by_key(|(_, k)| k.used);
            let Some(id) = oldest.map(|(id, _)| id.clone()) else {
                break;
            };
            if let Some(gone) = inner.known.remove(&id) {
                inner.weight -= gone.weight;
            }
        }
    }
}

/// Where a request's copies are to be found.
pub(crate) struct Source<'a> {
    pub(crate) cache: &'a IndexCache,
    pub(crate) hosting: BorrowedFd<'a>,
    /// One plain component: [`super::resolve`] checked it.
    pub(crate) project_id: &'a str,
    pub(crate) deployment_id: &'a str,
    pub(crate) version: u64,
    pub(crate) tree: TreeId,
}

/// A file the index knows, and the folder with its copies.
pub(crate) struct Found {
    dir: OwnedFd,
    record: Record,
}

impl Source<'_> {
    /// What is known of the file at `path` (its parts from the deployment's root), which has
    /// `size` bytes. `None`: not looked at yet, or the index can't be read.
    pub(crate) fn find<'p>(
        &self,
        path: impl IntoIterator<Item = &'p [u8]>,
        size: u64,
    ) -> Option<Found> {
        let folder = format!("{}/{}", self.project_id, static_copies::DIR);
        let dir = beneath::open_dir(self.hosting, &folder)?;
        let name = static_copies::index_name(&format!("v{}", self.version));
        let Entry::File(file, _) = beneath::lookup(dir.as_fd(), [OsStr::new(&name)]) else {
            return None;
        };
        let from = TreeId::from(&file.metadata().ok()?);
        let index = match self.cache.get(self.deployment_id, from) {
            Some(index) => index,
            None => {
                let mut bytes = Vec::new();
                let max = static_copies::MAX_INDEX_BYTES as u64;
                file.take(max + 1).read_to_end(&mut bytes).ok()?;
                let index = Arc::new(Index::from_bytes(&bytes)?);
                self.cache
                    .put(self.deployment_id, from, index.clone(), bytes.len());
                index
            }
        };
        if index.tree != self.tree {
            return None;
        }
        let record = *index.find(PathKey::of(path))?;
        (record.size == size).then_some(Found { dir, record })
    }
}

impl Found {
    pub(crate) fn content(&self) -> &static_copies::Hash {
        &self.record.content
    }

    /// The copies there should be, with their sizes.
    pub(crate) fn copies(&self) -> impl Iterator<Item = (Encoding, u64)> + '_ {
        (Encoding::ALL.into_iter())
            .map(|e| (e, size_of(&self.record, e)))
            .filter(|&(_, size)| size > 0)
    }

    /// The copy, unless it is gone or not whole: then the file itself is sent.
    pub(crate) fn open(&self, encoding: Encoding) -> Option<File> {
        let name = copy_name(&self.record.content, encoding);
        match beneath::lookup(self.dir.as_fd(), [OsStr::new(&name)]) {
            Entry::File(file, size) if size == size_of(&self.record, encoding) => Some(file),
            _ => None,
        }
    }
}
