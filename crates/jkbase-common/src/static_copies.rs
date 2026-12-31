//! The compressed copies of a project's static files, as they are on disk (docs/static-edge-cdn-design.md,
//! "Compression"): the proxy makes and serves them, the storage accounting counts them.
//!
//! `hosting/<project>/compressed/`, beside the deployments:
//! - `<sha256 of the original>.br` and `.gz`: the copies, one each however many files and versions
//!   have those bytes;
//! - `v<N>.index` ([`Index`]): what is known of the files of version N.
//!
//! In the project's own folder, so no project can get another's, and whoever deletes the project
//! takes them along, also a server that doesn't know them. Nothing else depends on them: without a
//! valid index the file itself is sent.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The folder in the project's.
pub const DIR: &str = "compressed";
/// Most files of a version that get copies, the largest first.
pub const MAX_FILES: usize = 4000;
/// Most bytes of an index.
pub const MAX_INDEX_BYTES: usize = HEADER + MAX_FILES * RECORD + CHECKSUM;

const MAGIC: &[u8; 8] = b"jkcopy01";
const HEADER: usize = 48;
const RECORD: usize = 72;
const CHECKSUM: usize = 32;

/// `version` is the deployment folder's name, `v<N>`.
pub fn index_name(version: &str) -> String {
    format!("{version}.index")
}

pub type Hash = [u8; 32];

/// A file's name in the index: a hash of its path in the deployment's tree (`a/b`,
/// `_site_x/a/b`), so that every record has the same size however long a tenant's paths are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathKey([u8; 16]);

impl PathKey {
    pub fn of<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut h = Sha256::new();
        for part in parts {
            h.update(b"/");
            h.update(part);
        }
        let mut key = [0; 16];
        key.copy_from_slice(&h.finalize()[..16]);
        Self(key)
    }
}

/// One file: its content, and the sizes of the copies there are of it (0: none, as it hardly shrinks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub path: PathKey,
    pub content: Hash,
    pub size: u64,
    pub brotli: u64,
    pub gzip: u64,
}

/// Which tree an index describes. A store restored from a backup may give a version number out
/// again; the folder it then names is another one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeId {
    pub inode: u64,
    pub changed: (i64, i64),
}

impl From<&std::fs::Metadata> for TreeId {
    fn from(md: &std::fs::Metadata) -> Self {
        Self {
            inode: md.ino(),
            changed: (md.ctime(), md.ctime_nsec()),
        }
    }
}

/// What is known of one version's files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    pub tree: TreeId,
    /// Whether every file was looked at. If not, the rest is still to come.
    pub complete: bool,
    /// Sorted by path.
    records: Vec<Record>,
}

impl Index {
    pub fn new(tree: TreeId, complete: bool, mut records: Vec<Record>) -> Self {
        records.sort_by_key(|r| r.path);
        records.dedup_by_key(|r| r.path);
        records.truncate(MAX_FILES);
        Self {
            tree,
            complete,
            records,
        }
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    pub fn find(&self, path: PathKey) -> Option<&Record> {
        let at = self.records.binary_search_by_key(&path, |r| r.path).ok()?;
        Some(&self.records[at])
    }

    /// The bytes of the copies it names, each once.
    pub fn copies_bytes(&self) -> u64 {
        let mut seen = std::collections::HashSet::new();
        (self.records.iter())
            .filter(|r| seen.insert(r.content))
            .fold(0, |sum, r| {
                sum.saturating_add(r.brotli.saturating_add(r.gzip))
            })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + self.records.len() * RECORD + CHECKSUM);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.tree.inode.to_le_bytes());
        out.extend_from_slice(&self.tree.changed.0.to_le_bytes());
        out.extend_from_slice(&self.tree.changed.1.to_le_bytes());
        out.extend_from_slice(&self.copies_bytes().to_le_bytes());
        out.extend_from_slice(&(self.records.len() as u32).to_le_bytes());
        out.extend_from_slice(&u32::from(self.complete).to_le_bytes());
        for r in &self.records {
            out.extend_from_slice(&r.path.0);
            out.extend_from_slice(&r.content);
            for n in [r.size, r.brotli, r.gzip] {
                out.extend_from_slice(&n.to_le_bytes());
            }
        }
        let sum = Sha256::digest(&out);
        out.extend_from_slice(&sum);
        out
    }

    /// `None` for anything but a whole index: it is written without waiting for the disk, so a
    /// power cut may leave half of one.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (body, sum) = bytes.split_at_checked(bytes.len().checked_sub(CHECKSUM)?)?;
        let (header, records) = body.split_at_checked(HEADER)?;
        let count = u32::from_le_bytes(header[40..44].try_into().ok()?) as usize;
        if &header[..8] != MAGIC
            || count > MAX_FILES
            || records.len() != count * RECORD
            || Sha256::digest(body).as_slice() != sum
        {
            return None;
        }
        let u64_at = |b: &[u8], at: usize| Some(u64::from_le_bytes(b[at..at + 8].try_into().ok()?));
        let records = (records.chunks_exact(RECORD))
            .map(|r| {
                Some(Record {
                    path: PathKey(r[..16].try_into().ok()?),
                    content: r[16..48].try_into().ok()?,
                    size: u64_at(r, 48)?,
                    brotli: u64_at(r, 56)?,
                    gzip: u64_at(r, 64)?,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            tree: TreeId {
                inode: u64_at(header, 8)?,
                changed: (u64_at(header, 16)? as i64, u64_at(header, 24)? as i64),
            },
            complete: header[44] != 0,
            records,
        })
    }
}

/// The bytes of the copies of the version in `deployment_dir` (`…/deployments/v<N>`), from its
/// index's header alone: this is asked every minute for every project.
pub(crate) fn copies_bytes_of(deployment_dir: &Path) -> u64 {
    let read = || {
        let version = deployment_dir.file_name()?.to_str()?;
        let project = deployment_dir.parent()?.parent()?;
        let file = std::fs::File::open(project.join(DIR).join(index_name(version))).ok()?;
        let mut header = [0; HEADER];
        file.take(HEADER as u64).read_exact(&mut header).ok()?;
        (&header[..8] == MAGIC).then(|| u64::from_le_bytes(header[32..40].try_into().unwrap()))
    };
    read().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_index_comes_back_whole_or_not_at_all() {
        let record = |name: &str, content: u8| Record {
            path: PathKey::of([name.as_bytes()]),
            content: [content; 32],
            size: 100,
            brotli: 20,
            gzip: 30,
        };
        let tree = TreeId {
            inode: 7,
            changed: (-1, 5),
        };
        let index = Index::new(
            tree,
            true,
            vec![record("a", 1), record("b", 2), record("c", 1)],
        );
        assert_eq!(index.copies_bytes(), 100, "the same content once");
        let bytes = index.to_bytes();
        assert_eq!(Index::from_bytes(&bytes).as_ref(), Some(&index));
        assert_eq!(
            index.find(PathKey::of([b"b".as_slice()])),
            Some(&record("b", 2))
        );
        assert_eq!(index.find(PathKey::of([b"d".as_slice()])), None);
        for cut in [0, 31, 40, HEADER, bytes.len() - 1] {
            assert_eq!(Index::from_bytes(&bytes[..cut]), None, "{cut}");
        }
        let mut flipped = bytes.clone();
        flipped[HEADER + 20] ^= 1;
        assert_eq!(Index::from_bytes(&flipped), None);
    }
}
