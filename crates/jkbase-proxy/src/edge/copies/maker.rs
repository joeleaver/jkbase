//! Makes the compressed copies in the background, for the projects the edge serves.
//!
//! One file of one project at a time, on one thread, so all projects together never take more than
//! one core. Projects take turns of [`SLICE`], and each has [`CPU_A_DAY`]: a tenant who deploys new
//! large files all day pays with their own copies, not with anybody else's. What a turn achieved is
//! in the index, so nothing about a project's files stays in memory between turns, and a restart
//! loses at most one.
//!
//! Nothing waits for the disk to have a copy (`fsync` per file would stall the hard disks): a copy
//! cut short by a power failure has the wrong size, which the edge and the next [`sweep`] see, and
//! an index carries its own checksum.

use super::super::beneath::{self, Entry};
use super::super::{EdgeInner, EdgeMode, StaticEdge};
use super::child::worth_it;
use super::child_run::Ended;
pub use super::child_run::Program;
use super::tree::{self, Candidate};
use super::{copy_name, read_index, size_of};
use jkbase_common::served_deployment::ServedDeployment;
use jkbase_common::static_copies::{self, Hash, Index, Record, TreeId};
use jkbase_routing::encoding::Encoding;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a project's turn lasts; the file it is at is finished.
const SLICE: Duration = Duration::from_secs(30);
/// Most CPU time spent on one project in [`DAY`].
const CPU_A_DAY: Duration = Duration::from_secs(20 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// How often a project whose copies are made is asked whether it still has room for them.
const LOOK_AGAIN: Duration = Duration::from_secs(10 * 60);
/// And one that had none, or where something failed.
const TRY_AGAIN: Duration = Duration::from_secs(60 * 60);
/// So many files failing end a turn.
const MOST_FAILURES: usize = 3;
/// Most bytes of copies kept per project, those of the version it serves aside.
const MAX_KEPT: u64 = 2 << 30;

/// What a project may still store.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    /// Of its own quota, not counting the copies it has.
    pub bytes: u64,
    /// The host's disk is too full to make any for now. Those there are stay.
    pub disk_full: bool,
}

/// Asked before each turn. Reads the disk: only from the maker's thread.
pub type AskRoom = Box<dyn Fn(&str) -> anyhow::Result<Room> + Send>;

pub struct Maker {
    edge: Arc<EdgeInner>,
    hosting: OwnedFd,
    program: Program,
    room: AskRoom,
    seen: HashMap<String, Seen>,
}

/// What is remembered of a project, for [`DAY`] from its first turn.
struct Seen {
    since: Instant,
    cpu: Duration,
    deployment: String,
    next: Instant,
    /// The deployments' folder at the last [`sweep`]: it changes when a version comes or goes.
    swept: Option<TreeId>,
}

/// How a project's turn ended.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    /// Its time was up.
    More,
    Complete,
    /// No room, or a failure that may pass.
    Later,
    /// Nothing left of its [`CPU_A_DAY`].
    Spent,
}

impl Maker {
    /// `hosting_dir`: as in [`super::super::EdgeConfig`].
    pub fn new(
        edge: &StaticEdge,
        hosting_dir: &Path,
        program: Program,
        room: AskRoom,
    ) -> io::Result<Self> {
        Ok(Self {
            edge: edge.inner.clone(),
            hosting: beneath::open_base(hosting_dir)?,
            program,
            room,
            seen: HashMap::new(),
        })
    }

    /// Give each project that has something to do a turn. `true`: there is more to do.
    pub fn round(&mut self) -> bool {
        // A deploy takes the project off the table for a moment: what it used is kept all the same.
        self.seen.retain(|_, s| s.since.elapsed() < DAY);
        let mut more = false;
        for (id, served) in self.edge.served.all() {
            if !self.edge.switch.compresses() {
                return false;
            }
            if self.edge.mode_for(&id) == EdgeMode::Serve {
                more |= self.turn(&id, &served);
            }
        }
        more
    }

    fn turn(&mut self, id: &str, served: &ServedDeployment) -> bool {
        let now = Instant::now();
        let mut seen = self.seen.remove(id).unwrap_or_else(|| Seen {
            since: now,
            cpu: Duration::ZERO,
            deployment: String::new(),
            next: now,
            swept: None,
        });
        if seen.deployment != served.deployment_id {
            seen.deployment = served.deployment_id.clone();
            seen.next = now;
        }
        let mut more = false;
        if seen.next <= now {
            let turn = self
                .look(id, served.version, &mut seen)
                .unwrap_or_else(|e| {
                    tracing::warn!(project_id = id, error = %format!("{e:#}"),
                    "static files not compressed for now");
                    Turn::Later
                });
            more = turn == Turn::More;
            seen.next = match turn {
                Turn::More => now,
                Turn::Complete => now + LOOK_AGAIN,
                Turn::Later => now + TRY_AGAIN,
                Turn::Spent => seen.since + DAY,
            };
        }
        self.seen.insert(id.to_string(), seen);
        more
    }

    fn look(&self, id: &str, version: u64, seen: &mut Seen) -> anyhow::Result<Turn> {
        let version = format!("v{version}");
        let deployments = format!("{id}/deployments");
        let (Some(project), Some(versions)) = (
            beneath::open_dir(self.hosting.as_fd(), id),
            beneath::open_dir(self.hosting.as_fd(), &deployments),
        ) else {
            return Ok(Turn::Later);
        };
        let Some(tree) = beneath::open_dir(versions.as_fd(), &version) else {
            return Ok(Turn::Later);
        };
        let Some(copies) = Copies::open(&project)? else {
            return Ok(Turn::Later);
        };
        let tree_id = beneath::tree_id(tree.as_fd())?;
        let now = beneath::tree_id(versions.as_fd())?;
        if seen.swept != Some(now) {
            copies.sweep(&versions, &version)?;
            seen.swept = Some(now);
        }
        let mut index = read_index(copies.dir.as_fd(), &version, tree_id)
            .unwrap_or_else(|| Index::new(tree_id, false, Vec::new()));
        let room = (self.room)(id)?;
        if index.copies_bytes() > room.bytes {
            tracing::info!(
                project_id = id,
                version,
                bytes = index.copies_bytes(),
                "compressed copies dropped: the project needs the storage"
            );
            let without = (index.records().iter().copied())
                .filter(|r| r.brotli == 0 && r.gzip == 0)
                .collect();
            copies.write_index(&version, &Index::new(tree_id, false, without))?;
            copies.sweep(&versions, &version)?;
            return Ok(Turn::Later);
        }
        if index.complete {
            return Ok(Turn::Complete);
        }
        if room.disk_full {
            return Ok(Turn::Later);
        }

        let files = tree::candidates(tree.as_fd());
        let mut known = copies.known()?;
        let mut records: Vec<Record> = Vec::new();
        let mut todo = Vec::new();
        for file in &files {
            match index.find(file.key()).filter(|r| r.size == file.size) {
                Some(record) => records.push(*record),
                None => todo.push(file),
            }
        }
        let started = Instant::now();
        let mut stored = index.copies_bytes();
        let mut turn = Turn::Complete;
        let mut failed = Vec::new();
        for file in todo {
            if seen.cpu >= CPU_A_DAY {
                turn = Turn::Spent;
                break;
            }
            // The switch holds from the next file on.
            if started.elapsed() >= SLICE || !self.edge.switch.compresses() {
                turn = Turn::More;
                break;
            }
            // Its copies take about half of it together.
            if stored + file.size > room.bytes {
                turn = Turn::Later;
                continue;
            }
            match self.record(&tree, file, &copies, &mut known, &mut seen.cpu) {
                Ok(Some(record)) => {
                    records.push(record);
                    stored = stored.saturating_add(record.brotli + record.gzip);
                }
                Ok(None) => {}
                Err(e) => {
                    // One file must not keep the others from their turn, nor a host where nothing
                    // works try them all.
                    failed.push(e);
                    if failed.len() == MOST_FAILURES {
                        break;
                    }
                }
            }
        }
        index = Index::new(tree_id, turn == Turn::Complete && failed.is_empty(), records);
        copies.write_index(&version, &index)?;
        if let Some(e) = failed.pop() {
            return Err(e.into());
        }
        if index.complete {
            let made = index.records().iter().filter(|r| r.brotli + r.gzip > 0);
            tracing::info!(
                project_id = id,
                version,
                files = files.len(),
                compressed = made.clone().count(),
                original_bytes = made.map(|r| r.size).sum::<u64>(),
                copies_bytes = index.copies_bytes(),
                cpu_secs_today = seen.cpu.as_secs(),
                "static files compressed"
            );
        }
        Ok(turn)
    }

    /// Hash one file, and make the copies its content doesn't have yet. `None`: not a file any
    /// more, or not one the host opens.
    fn record(
        &self,
        tree: &OwnedFd,
        file: &Candidate,
        copies: &Copies,
        known: &mut HashMap<Hash, (u64, u64)>,
        cpu: &mut Duration,
    ) -> io::Result<Option<Record>> {
        let Entry::File(original, size) = beneath::lookup(tree.as_fd(), file.parts()) else {
            return Ok(None);
        };
        let hex = self.program.hash(&original, cpu)?;
        let content = unhex(&hex).ok_or_else(|| io::Error::other("not a hash"))?;
        let (brotli, gzip) = match known.get(&content) {
            Some(sizes) => *sizes,
            None => {
                let mut make = |encoding| {
                    copies.make(
                        &self.program,
                        &original,
                        (size, &hex),
                        &content,
                        encoding,
                        cpu,
                    )
                };
                (make(Encoding::Brotli)?, make(Encoding::Gzip)?)
            }
        };
        known.insert(content, (brotli, gzip));
        Ok(Some(Record {
            path: file.key(),
            content,
            size,
            brotli,
            gzip,
        }))
    }
}

fn unhex(hex: &str) -> Option<Hash> {
    let mut out = [0; 32];
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// A project's copies folder, held by one server at a time: during a restart there are two.
struct Copies {
    dir: OwnedFd,
    _lock: File,
}

const LOCK: &str = ".lock";
const UNFINISHED: &str = "unfinished";

/// Files in an open folder, by the descriptor: once the project is deleted its folder is gone for
/// good, and nothing made here can turn up in the next one of that name.
fn in_dir(dir: &impl AsRawFd, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))
}

impl Copies {
    /// Made if it isn't there. `None`: another server is at it.
    fn open(project: &OwnedFd) -> io::Result<Option<Self>> {
        match std::fs::create_dir(in_dir(project, static_copies::DIR)) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let dir = beneath::open_dir(project.as_fd(), static_copies::DIR)
            .ok_or_else(|| io::Error::other("the copies folder isn't one"))?;
        let lock = (File::options().write(true).create(true).truncate(false))
            .mode(0o600)
            .open(in_dir(&dir, LOCK))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self { dir, _lock: lock })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    /// Make the copy of `original` in `encoding` and return its size, 0 if it isn't worth one.
    fn make(
        &self,
        program: &Program,
        original: &File,
        (size, hex): (u64, &str),
        content: &Hash,
        encoding: Encoding,
        cpu: &mut Duration,
    ) -> io::Result<u64> {
        let unfinished = in_dir(&self.dir, UNFINISHED);
        let to = (File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true))
        .mode(0o600)
        .open(&unfinished)?;
        let output = to.try_clone()?;
        let ended = program.compress(original, (size, hex), encoding.suffix(), output, cpu)?;
        let made = to.metadata()?.len();
        if ended == Ended::NotWorthIt || !worth_it(size, made) {
            std::fs::remove_file(&unfinished)?;
            return Ok(0);
        }
        std::fs::rename(
            &unfinished,
            in_dir(&self.dir, &copy_name(content, encoding)),
        )?;
        Ok(made)
    }

    fn write_index(&self, version: &str, index: &Index) -> io::Result<()> {
        let unfinished = in_dir(&self.dir, UNFINISHED);
        std::fs::write(&unfinished, index.to_bytes())?;
        let name = static_copies::index_name(version);
        std::fs::rename(&unfinished, in_dir(&self.dir, &name))
    }

    /// The versions with an index here, whatever tree it is about.
    fn indexes(&self) -> io::Result<Vec<(String, Index)>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(in_dir(&self.dir, ""))? {
            let name = entry?.file_name();
            let Some(version) = name.to_str().and_then(|n| n.strip_suffix(".index")) else {
                continue;
            };
            let max = static_copies::MAX_INDEX_BYTES;
            if let Ok(Some(bytes)) =
                beneath::read_small(self.dir.as_fd(), &format!("{version}.index"), max)
                && let Some(index) = Index::from_bytes(&bytes)
            {
                out.push((version.to_string(), index));
            }
        }
        Ok(out)
    }

    /// The copies there are, by content, also of files found not worth one.
    fn known(&self) -> io::Result<HashMap<Hash, (u64, u64)>> {
        let mut known = HashMap::new();
        for (_, index) in self.indexes()? {
            known.extend((index.records().iter()).map(|r| (r.content, (r.brotli, r.gzip))));
        }
        Ok(known)
    }

    /// Remove what no version in `versions` needs, and forget copies that are gone or not whole, so
    /// that they are made again. Past [`MAX_KEPT`], the oldest versions lose theirs; the one served,
    /// `serving`, never does.
    fn sweep(&self, versions: &OwnedFd, serving: &str) -> io::Result<()> {
        let mut files = HashMap::new();
        for entry in std::fs::read_dir(in_dir(&self.dir, ""))? {
            let entry = entry?;
            if let Ok(name) = entry.file_name().into_string() {
                files.insert(name, entry.metadata()?.len());
            }
        }
        let mut wanted: HashSet<String> = [LOCK.to_string()].into();
        let mut indexes = self.indexes()?;
        let number = |v: &str| v.strip_prefix('v').and_then(|n| n.parse::<u64>().ok());
        indexes.sort_by_key(|(v, _)| std::cmp::Reverse((v == serving, number(v))));
        let mut kept = 0u64;
        for (version, index) in indexes {
            let tree = beneath::open_dir(versions.as_fd(), &version);
            let tree = tree.and_then(|t| beneath::tree_id(t.as_fd()).ok());
            if tree != Some(index.tree) || (version != serving && kept > MAX_KEPT) {
                continue;
            }
            let there = |r: &Record| {
                (Encoding::ALL.into_iter()).all(|e| {
                    let size = size_of(r, e);
                    size == 0 || files.get(&copy_name(&r.content, e)) == Some(&size)
                })
            };
            let whole: Vec<Record> = index.records().iter().copied().filter(there).collect();
            for r in &whole {
                for e in Encoding::ALL.into_iter().filter(|&e| size_of(r, e) > 0) {
                    if wanted.insert(copy_name(&r.content, e)) && version != serving {
                        kept = kept.saturating_add(size_of(r, e));
                    }
                }
            }
            if whole.len() != index.records().len() {
                self.write_index(&version, &Index::new(index.tree, false, whole))?;
            }
            wanted.insert(static_copies::index_name(&version));
        }
        for name in files.keys().filter(|n| !wanted.contains(*n)) {
            match std::fs::remove_file(in_dir(&self.dir, name)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}
