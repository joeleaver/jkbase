//! Going through the stores: which files are pieces, in an order a later run can take up again, and
//! what a piece's two ends say.
//!
//! ```text
//! <project>/.segments/<2 hex>/<id>                a piece
//! <project>/[.migrating-]<bucket>/<stem>          layout 1, a piece if <stem>.meta is there
//! <project>/[.migrating-]<bucket>/.uploads/<id>/part-<n>     the same, if part-<n>.md5 is
//! ```
//!
//! Layout 1 is what a store not opened since its index came holds (`jkbase_objectstore`'s `legacy`).
//! `.unmigrated/`, which nothing serves, is left out.
//!
//! **Order:** a directory's entries go by a hash of their names, the [`BATCH`] smallest at a time, so
//! memory is bounded whatever a tenant made. The place is a hash per level: the last one is done, those
//! before it are the directories it is in. Entries that come and go shift nothing. The names are counted
//! in the same order first: a directory's pieces all at once, before the place moves into it.

use crate::pace::Pace;
use crate::position::{Counts, Form, Place, Position};
use crate::{Path, Stop, failed};
use jkbase_objectstore::aws_chunked::{closing, opening};
use rustix::fs::{self, Advice, FileType, Mode, OFlags, RawDir, ResolveFlags};
use rustix::io::{Errno, ReadWriteFlags};
use sha2::{Digest, Sha256};
use std::collections::BinaryHeap;
use std::ffi::CString;
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::num::NonZeroU64;
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::{Duration, Instant};

/// Entries of one directory held at once.
const BATCH: usize = 16 * 1024;

/// Names listed in one step: a few blocks of a directory.
const NAMES_A_STEP: u64 = 512;

const SAVE_EVERY: Duration = Duration::from_secs(60);

const HEAD: usize = 128;
const TAIL: usize = 512;

/// The place before the first entry. No entry has hash 0.
pub const START: [u64; 1] = [0];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Stores,
    Project,
    Segments,
    Fan,
    Bucket,
    Uploads,
    Upload,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum What {
    Piece,
    Dir(Kind),
}

/// As the server has it (`is_valid_project_id`): these alone are ever printed.
pub fn is_project(name: &[u8]) -> bool {
    let ok = |b: &u8| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-');
    (1..=63).contains(&name.len()) && name.iter().all(ok)
}

fn is_hex(name: &[u8]) -> bool {
    let ok = |b: &u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    (1..=64).contains(&name.len()) && name.iter().all(ok)
}

impl Kind {
    /// What `name` in such a directory leads to, and under which name. `None`: not ours to open.
    fn entry(self, name: &[u8]) -> Option<(What, &[u8])> {
        let dir = |kind, is: bool| is.then_some((What::Dir(kind), name));
        // Written after its piece, so the piece is whole.
        let beside = |suffix: &[u8]| name.strip_suffix(suffix).filter(|n| !n.starts_with(b"."));
        match self {
            Kind::Stores => dir(Kind::Project, is_project(name)),
            Kind::Project if name == b".segments" => dir(Kind::Segments, true),
            Kind::Project => dir(
                Kind::Bucket,
                !name.starts_with(b".") || name.starts_with(b".migrating-"),
            ),
            Kind::Segments => dir(Kind::Fan, name.len() == 2 && is_hex(name)),
            Kind::Fan => is_hex(name).then_some((What::Piece, name)),
            Kind::Bucket if name == b".uploads" => dir(Kind::Uploads, true),
            Kind::Bucket => {
                let stem = beside(b".meta").filter(|n| !n.is_empty())?;
                Some((What::Piece, stem))
            }
            Kind::Uploads => dir(Kind::Upload, is_hex(name)),
            Kind::Upload => {
                let part = beside(b".md5").filter(|n| n.starts_with(b"part-"))?;
                Some((What::Piece, part))
            }
        }
    }
}

/// Ordered by `key` first.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    key: u64,
    what: What,
    name: CString,
}

fn key(name: &[u8]) -> u64 {
    let hash = Sha256::digest(name);
    u64::from_be_bytes(hash[..8].try_into().expect("8 bytes")).max(1)
}

/// The stores' folder, by a path without links.
pub fn open_stores(path: &Path) -> Result<OwnedFd, Stop> {
    if path.file_name().is_none_or(|n| n != "objectstore") {
        return Err(Stop::Failed(
            "the stores are in a folder called objectstore".into(),
        ));
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    without_atime(flags, |flags| {
        let links = ResolveFlags::NO_SYMLINKS;
        fs::openat2(fs::CWD, path, flags, Mode::empty(), links)
    })
    .map_err(|e| failed("opening the stores", e))
}

/// Only a file's owner and root may ask for no access time.
fn without_atime(
    flags: OFlags,
    open: impl Fn(OFlags) -> Result<OwnedFd, Errno>,
) -> Result<OwnedFd, Errno> {
    match open(flags | OFlags::NOATIME) {
        Err(Errno::PERM) => open(flags),
        r => r,
    }
}

/// The stores' file system.
pub fn device(stores: &OwnedFd) -> Result<u64, Stop> {
    let stat = fs::fstat(stores).map_err(|e| failed("the stores", e))?;
    Ok(stat.st_dev)
}

/// Go on from `position`, which is right whenever this returns: counting pieces by their names alone,
/// or once that is done, reading them.
pub fn go_on(
    stores: &OwnedFd,
    pace: &mut Pace,
    position: &mut Position,
    place: Option<&Place>,
) -> Result<(), Stop> {
    let mut w = Walk {
        dev: device(stores)?,
        reading: position.counted,
        pace,
        position,
        place,
        project: String::new(),
        saved: Instant::now(),
    };
    w.dir(stores, Kind::Stores, 0)
}

struct Walk<'a, 'h> {
    pace: &'a mut Pace<'h>,
    position: &'a mut Position,
    /// `None`: nothing is kept.
    place: Option<&'a Place>,
    /// Or only counting names.
    reading: bool,
    /// The stores' file system: nothing mounted in them is entered.
    dev: u64,
    project: String,
    saved: Instant,
}

impl Walk<'_, '_> {
    /// Everything in `dir`, `depth` levels down, after the place in `at[depth..]`.
    fn dir(&mut self, dir: &OwnedFd, kind: Kind, depth: usize) -> Result<(), Stop> {
        // The entry to go on in, or the first after the one that is done.
        let (mut from, mut inside) = match self.position.at.get(depth..) {
            Some([done]) => (done.saturating_add(1), Vec::new()),
            Some([within, rest @ ..]) => (*within, rest.to_vec()),
            _ => (1, Vec::new()),
        };
        // The place moves only once the whole directory was listed, so its pieces are not counted yet.
        let mut first = from == 1 && inside.is_empty();
        let mut unlisted = false;
        loop {
            let (batch, more) = self.list(dir, kind, from, first, &mut unlisted)?;
            // Whole projects would be missing. Nothing of this listing is used, so the place is still
            // right for the next run.
            if unlisted && kind == Kind::Stores {
                return Err(Stop::Failed("the stores' folder can't be listed".into()));
            }
            let Some(last) = batch.last().map(|e| e.key) else {
                break;
            };
            for e in batch {
                let inside = std::mem::take(&mut inside);
                match e.what {
                    What::Piece => self.piece(dir, &e.name)?,
                    What::Dir(child) => {
                        if kind == Kind::Stores {
                            self.project = e.name.to_string_lossy().into_owned();
                        }
                        self.position.at.truncate(depth);
                        self.position.at.push(e.key);
                        if e.key == from && !inside.is_empty() {
                            self.position.at.extend(inside);
                        } else {
                            self.position.at.extend(START);
                        }
                        match self.open(dir, &e.name, FileType::Directory) {
                            Ok(d) => self.dir(&d, child, depth + 1)?,
                            Err(Errno::NOENT) => {}
                            Err(_) => self.error()?,
                        }
                    }
                }
                self.position.at.truncate(depth);
                self.position.at.push(e.key);
            }
            first = false;
            match last.checked_add(1) {
                Some(next) if more => from = next,
                _ => break,
            }
        }
        // Told once, when nothing can bring the directory's listing back.
        if unlisted {
            self.error()?;
        }
        Ok(())
    }

    /// The [`BATCH`] entries of `dir` with the smallest keys not below `from`, and whether there are
    /// more. Only counting, pieces are counted (`first`) and left out.
    fn list(
        &mut self,
        dir: &OwnedFd,
        kind: Kind,
        from: u64,
        first: bool,
        unlisted: &mut bool,
    ) -> Result<(Vec<Entry>, bool), Stop> {
        let mut found = BinaryHeap::new();
        let mut buf = [MaybeUninit::uninit(); 32 * 1024];
        if fs::seek(dir, fs::SeekFrom::Start(0)).is_err() {
            *unlisted = true;
            return Ok((Vec::new(), false));
        }
        let (mut more, mut steps, mut entries, mut pieces) = (false, 0u64, 0u64, 0u64);
        let mut names = RawDir::new(dir, &mut buf);
        for n in 0u64.. {
            if n % NAMES_A_STEP == 0 {
                self.step()?;
                steps += 1;
            }
            let name = match names.next() {
                None | Some(Err(Errno::NOENT)) => break,
                Some(Err(_)) => {
                    *unlisted = true;
                    break;
                }
                Some(Ok(e)) => e,
            };
            let Some((what, name)) = kind.entry(name.file_name().to_bytes()) else {
                continue;
            };
            entries += 1;
            if what == What::Piece && !self.reading {
                pieces += 1;
                continue;
            }
            let key = key(name);
            if key < from {
                continue;
            }
            if found.len() == BATCH {
                more = true;
                if found.peek().is_some_and(|e: &Entry| e.key <= key) {
                    continue;
                }
                found.pop();
            }
            let name = CString::new(name).expect("a file name holds no NUL");
            found.push(Entry { key, what, name });
        }
        if first && !self.reading {
            self.position.pieces += pieces;
            // Reading, it is listed once for every batch.
            self.position.listings += steps * entries.div_ceil(BATCH as u64).max(1);
        }
        let mut found = found.into_sorted_vec();
        // A directory changed while it is listed may give a name twice.
        found.dedup();
        Ok((found, more))
    }

    fn step(&mut self) -> Result<(), Stop> {
        if self.saved.elapsed() >= SAVE_EVERY
            && let Some(place) = self.place
        {
            place.save(self.position)?;
            self.saved = Instant::now();
        }
        self.pace.step()
    }

    /// `None` while only counting.
    fn counts(&mut self) -> Result<Option<&mut Counts>, Stop> {
        if !self.reading {
            return Ok(None);
        }
        self.position.project(&self.project).map(Some)
    }

    fn error(&mut self) -> Result<(), Stop> {
        if let Some(c) = self.counts()? {
            c.errors += 1;
        }
        Ok(())
    }

    /// One name in `dir`, never through a link or onto another file system. `NOENT`: it is gone.
    fn open(&self, dir: &OwnedFd, name: &CString, is: FileType) -> Result<OwnedFd, Errno> {
        // A handle to the name alone: a pipe or a device would notice being opened.
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let found = fs::openat(dir, name, flags, Mode::empty())?;
        let stat = fs::fstat(&found)?;
        if stat.st_dev != self.dev {
            return Err(Errno::XDEV);
        }
        if FileType::from_raw_mode(stat.st_mode) != is {
            return Err(Errno::INVAL);
        }
        // The very file that was looked at, whatever has its name now.
        let same = format!("/proc/self/fd/{}", found.as_raw_fd());
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        without_atime(flags, |flags| fs::open(&same, flags, Mode::empty())).map_err(|e| match e {
            // No /proc, which is not a piece that is gone.
            Errno::NOENT => Errno::IO,
            e => e,
        })
    }

    fn piece(&mut self, dir: &OwnedFd, name: &CString) -> Result<(), Stop> {
        self.step()?;
        match self.open(dir, name, FileType::RegularFile).and_then(look) {
            // Deleted since it was listed.
            Err(Errno::NOENT) => {}
            Err(_) => self.error()?,
            Ok((len, form)) => {
                if let Some(c) = self.counts()? {
                    c.looked += 1;
                    if let Some(form) = form {
                        let (n, bytes) = &mut c.framed[form as usize];
                        *n += 1;
                        *bytes += len;
                    }
                }
            }
        }
        Ok(())
    }
}

/// A piece's length, and its form if it is framed.
fn look(fd: OwnedFd) -> Result<(u64, Option<Form>), Errno> {
    let stat = fs::fstat(&fd)?;
    let len = stat.st_size as u64;
    // No reading ahead.
    let _ = fs::fadvise(&fd, 0, None, Advice::Random);
    let mut piece = Piece {
        fd,
        ours: Vec::new(),
    };
    let (mut head, mut tail) = ([0; HEAD], [0; TAIL]);
    let head = &mut head[..len.min(HEAD as u64) as usize];
    piece.read(0, head)?;
    if opening(head).is_none() {
        return Ok((len, None));
    }
    let tail = &mut tail[..len.min(TAIL as u64) as usize];
    piece.read(len - tail.len() as u64, tail)?;
    Ok((len, form(len, head, tail)))
}

/// The form of a piece of `len` bytes that begins with `head` and ends with `tail`, if both are
/// framing, of one kind, and a stream of that length can be between them.
fn form(len: u64, head: &[u8], tail: &[u8]) -> Option<Form> {
    let (open, close) = (opening(head)?, closing(tail)?);
    if open.signed != close.signed {
        return None;
    }
    let close_at = len - tail.len() as u64 + close.at as u64;
    let fits = if open.size == 0 {
        // The first chunk is the last one: an empty upload.
        close_at == 0
    } else {
        let data_at = head.windows(2).position(|w| w == b"\r\n")? as u64 + 2;
        let next = data_at.checked_add(open.size)?.checked_add(2)?;
        // Between them at least one more chunk, of a byte, or nothing.
        let smallest = if open.signed { 87 } else { 6 };
        close_at == next || close_at.checked_sub(next)? >= smallest
    };
    fits.then_some(match (close.signed, close.checksum.is_some()) {
        (false, true) => Form::UnsignedTrailer,
        (false, false) => Form::Unsigned,
        (true, false) => Form::Signed,
        (true, true) => Form::SignedTrailer,
    })
}

/// A file whose pages this program brought into memory go again with it. Those that were there
/// already are the server's, and stay.
struct Piece {
    fd: OwnedFd,
    /// Where those pages begin.
    ours: Vec<u64>,
}

fn page_size() -> u64 {
    rustix::param::page_size() as u64
}

impl Piece {
    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<(), Errno> {
        let (page, end) = (page_size(), at + buf.len() as u64);
        let mut cached = true;
        for start in (at / page * page..end).step_by(page as usize) {
            let (from, to) = (start.max(at), (start + page).min(end));
            let part = &mut buf[(from - at) as usize..(to - at) as usize];
            let len = part.len();
            // Succeeds in full only from memory. Not every file system has it: then all count as ours.
            let parts = &mut [IoSliceMut::new(part)];
            if rustix::io::preadv2(&self.fd, parts, from, ReadWriteFlags::NOWAIT) != Ok(len) {
                self.ours.push(start);
                cached = false;
            }
        }
        if cached {
            return Ok(());
        }
        let mut done = 0;
        while done < buf.len() {
            match rustix::io::pread(&self.fd, &mut buf[done..], at + done as u64) {
                Ok(0) => return Err(Errno::IO),
                Ok(n) => done += n,
                Err(Errno::INTR) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        for start in &self.ours {
            let page = NonZeroU64::new(page_size());
            let _ = fs::fadvise(&self.fd, *start, page, Advice::DontNeed);
        }
    }
}
