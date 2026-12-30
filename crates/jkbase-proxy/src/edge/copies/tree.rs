//! The files of a deployment worth compressing. The tree is TENANT input: listed through confined
//! descriptors, no symlink followed, and bounded in number, depth and bytes of names.

use super::super::beneath;
use jkbase_common::static_copies::{MAX_FILES, PathKey};
use jkbase_routing::encoding::compressible;
use std::ffi::OsStr;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

/// Smaller ones fit a packet or two anyway.
const MIN_SIZE: u64 = 1024;
/// Larger ones are sent as they are.
const MAX_SIZE: u64 = 128 << 20;
/// Most bytes of originals per deployment, the largest files first.
const MAX_TOTAL: u64 = 1 << 30;
/// Most entries looked at, and folders one in another.
const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 32;
/// Most bytes of paths held.
const MAX_PATHS: usize = 8 << 20;

pub(super) struct Candidate {
    /// From the deployment's root, `/` between the parts.
    path: Vec<u8>,
    pub(super) size: u64,
}

impl Candidate {
    pub(super) fn parts(&self) -> impl Iterator<Item = &OsStr> {
        self.path.split(|&b| b == b'/').map(OsStr::from_bytes)
    }

    pub(super) fn key(&self) -> PathKey {
        PathKey::of(self.path.split(|&b| b == b'/'))
    }
}

/// The candidates beneath `tree`, the largest first: they save the most.
pub(super) fn candidates(tree: BorrowedFd<'_>) -> Vec<Candidate> {
    let mut found = Vec::new();
    let (mut entries, mut paths) = (0, 0);
    let mut folders = vec![Vec::new()];
    'all: while let Some(folder) = folders.pop() {
        let depth = folder.iter().filter(|&&b| b == b'/').count();
        let parts = (folder.split(|&b| b == b'/').filter(|p| !p.is_empty())).map(OsStr::from_bytes);
        let beneath::Entry::Dir(dir) = beneath::lookup(tree, parts) else {
            continue;
        };
        let Ok(list) = std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd())) else {
            continue;
        };
        for entry in list.flatten() {
            entries += 1;
            if entries > MAX_ENTRIES || paths > MAX_PATHS {
                break 'all;
            }
            let name = entry.file_name();
            // The platform's own files are never served; a site's folder is.
            let internal = folder.is_empty() && name.as_bytes().starts_with(b"_");
            if internal && !name.as_bytes().starts_with(b"_site_") {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let look = if kind.is_dir() {
                depth < MAX_DEPTH
            } else {
                kind.is_file() && !internal && compressible(Path::new(&name))
            };
            if !look {
                continue;
            }
            let mut path = folder.clone();
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend(name.into_vec());
            paths += path.len();
            if kind.is_dir() {
                folders.push(path);
            } else if let Ok(md) = entry.metadata()
                && (MIN_SIZE..=MAX_SIZE).contains(&md.len())
            {
                found.push(Candidate {
                    path,
                    size: md.len(),
                });
            }
        }
    }
    // By path too, so that each look at a deployment takes the same ones.
    found.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
    let mut total = 0;
    found.retain(|c| {
        total += c.size;
        total <= MAX_TOTAL
    });
    found.truncate(MAX_FILES);
    found
}
