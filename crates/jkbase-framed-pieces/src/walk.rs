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
//! before it are the directories it is in. Entries that come and go shift nothing.

use crate::pace::Pace;
use crate::position::{Counts, Form, Place, Position};
use crate::{Path, Stop, failed};
use jkbase_objectstore::aws_chunked::{closing, opening};
use jkbase_pace::priority::Normal;
use rustix::fs::{self, Advice, FileType, Mode, OFlags, RawDir, ResolveFlags};
use rustix::io::{Errno, ReadWriteFlags};
use sha2::{Digest, Sha256};
use std::collections::BinaryHeap;
use std::ffi::CString;
use std::io::IoSliceMut;
use std::mem::MaybeUninit;
use std::num::NonZeroU64;
use std::os::fd::OwnedFd;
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
    fs::openat2(
        fs::CWD,
        path,
        flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| failed("opening the stores", e))
}

/// How many pieces there are, by their names alone, and the steps that listing them took.
pub fn count(stores: &OwnedFd, pace: &mut Pace) -> Result<(u64, u64), Stop> {
    let mut w = Walk::new(stores, pace, START.to_vec(), None)?;
    w.dir(stores, Kind::Stores, 0)?;
    Ok((w.pieces, w.listings))
}

/// Go on from `position`, which is right whenever this returns.
pub fn read(
    stores: &OwnedFd,
    pace: &mut Pace,
    position: &mut Position,
    place: &Place,
) -> Result<(), Stop> {
    let at = position.at.clone();
    let mut w = Walk::new(stores, pace, at, Some((position, place)))?;
    let ended = w.dir(stores, Kind::Stores, 0);
    let at = std::mem::take(&mut w.at);
    position.at = at;
    ended
}

struct Walk<'a, 'h> {
    pace: &'a mut Pace<'h>,
    /// `None`: only counting names.
    reading: Option<(&'a mut Position, &'a Place)>,
    /// The stores' file system: nothing mounted in them is entered.
    dev: u64,
    at: Vec<u64>,
    project: String,
    pieces: u64,
    listings: u64,
    saved: Instant,
}

impl<'a, 'h> Walk<'a, 'h> {
    fn new(
        stores: &OwnedFd,
        pace: &'a mut Pace<'h>,
        at: Vec<u64>,
        reading: Option<(&'a mut Position, &'a Place)>,
    ) -> Result<Self, Stop> {
        let dev = fs::fstat(stores)
            .map_err(|e| failed("the stores", e))?
            .st_dev;
        Ok(Self {
            pace,
            reading,
            dev,
            at,
            project: String::new(),
            pieces: 0,
            listings: 0,
            saved: Instant::now(),
        })
    }

    /// Everything in `dir`, `depth` levels down, after the place in `at[depth..]`.
    fn dir(&mut self, dir: &OwnedFd, kind: Kind, depth: usize) -> Result<(), Stop> {
        // The entry to go on in, or the first after the one that is done.
        let (mut from, mut inside) = match self.at.get(depth..) {
            Some([done]) => (done.saturating_add(1), Vec::new()),
            Some([within, rest @ ..]) => (*within, rest.to_vec()),
            _ => (1, Vec::new()),
        };
        let (mut first, mut unlisted) = (true, false);
        loop {
            let batch = self.list(dir, kind, from, first, &mut unlisted)?;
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
                        self.at.truncate(depth);
                        self.at.push(e.key);
                        if e.key == from && !inside.is_empty() {
                            self.at.extend(inside);
                        } else {
                            self.at.extend(START);
                        }
                        match self.open(dir, &e.name, OFlags::DIRECTORY) {
                            Ok(d) => self.dir(&d, child, depth + 1)?,
                            Err(Errno::NOENT) => {}
                            Err(_) => self.error()?,
                        }
                    }
                }
                self.at.truncate(depth);
                self.at.push(e.key);
            }
            first = false;
            match last.checked_add(1) {
                Some(next) => from = next,
                None => break,
            }
        }
        // Told once, when nothing can bring the directory's listing back.
        if unlisted {
            self.error()?;
        }
        Ok(())
    }

    /// The [`BATCH`] entries of `dir` with the smallest keys not below `from`. Only counting, pieces
    /// are counted (`first`) and left out.
    fn list(
        &mut self,
        dir: &OwnedFd,
        kind: Kind,
        from: u64,
        first: bool,
        unlisted: &mut bool,
    ) -> Result<Vec<Entry>, Stop> {
        let mut found = BinaryHeap::new();
        let mut buf = [MaybeUninit::uninit(); 32 * 1024];
        if fs::seek(dir, fs::SeekFrom::Start(0)).is_err() {
            *unlisted = true;
            return Ok(Vec::new());
        }
        let mut names = RawDir::new(dir, &mut buf);
        for n in 0u64.. {
            if n % NAMES_A_STEP == 0 {
                self.step()?;
                self.listings += 1;
            }
            // Writers to the directory wait for its lock while it is read.
            let normal = names.is_buffer_empty().then(Normal::io);
            let next = names.next();
            drop(normal);
            let name = match next {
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
            if what == What::Piece && self.reading.is_none() {
                self.pieces += u64::from(first);
                continue;
            }
            let key = key(name);
            if key < from {
                continue;
            }
            if found.len() == BATCH {
                if found.peek().is_some_and(|e: &Entry| e.key <= key) {
                    continue;
                }
                found.pop();
            }
            let name = CString::new(name).expect("a file name holds no NUL");
            found.push(Entry { key, what, name });
        }
        let mut found = found.into_sorted_vec();
        // A directory changed while it is listed may give a name twice.
        found.dedup();
        Ok(found)
    }

    fn step(&mut self) -> Result<(), Stop> {
        if self.saved.elapsed() >= SAVE_EVERY
            && let Some((position, place)) = &mut self.reading
        {
            position.at.clone_from(&self.at);
            place.save(position)?;
            self.saved = Instant::now();
        }
        self.pace.step()
    }

    /// `None` while only counting.
    fn counts(&mut self) -> Result<Option<&mut Counts>, Stop> {
        match &mut self.reading {
            Some((position, _)) => position.project(&self.project).map(Some),
            None => Ok(None),
        }
    }

    fn error(&mut self) -> Result<(), Stop> {
        // The stores' own folder has no project to count it under, and nothing would be complete.
        if self.project.is_empty() {
            return Err(Stop::Failed("the stores' folder can't be listed".into()));
        }
        if let Some(c) = self.counts()? {
            c.errors += 1;
        }
        Ok(())
    }

    /// One name in `dir`, never through a link or onto another file system.
    fn open(&self, dir: &OwnedFd, name: &CString, also: OFlags) -> Result<OwnedFd, Errno> {
        // The lookup holds the directory's lock too.
        let _normal = Normal::io();
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | also;
        // Only a file's owner and root may ask for no access time.
        let fd = match fs::openat(dir, name, flags | OFlags::NOATIME, Mode::empty()) {
            Err(Errno::PERM) => fs::openat(dir, name, flags, Mode::empty())?,
            r => r?,
        };
        if fs::fstat(&fd)?.st_dev != self.dev {
            return Err(Errno::XDEV);
        }
        Ok(fd)
    }

    fn piece(&mut self, dir: &OwnedFd, name: &CString) -> Result<(), Stop> {
        self.step()?;
        let from = Instant::now();
        let looked = self.open(dir, name, OFlags::empty()).and_then(look);
        self.pace.took(from.elapsed());
        match looked {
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
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(Errno::INVAL);
    }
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
    ours: Vec<(u64, u64)>,
}

impl Piece {
    fn read(&mut self, at: u64, buf: &mut [u8]) -> Result<(), Errno> {
        // Succeeds in full only from memory. Not every file system has it: then all count as ours.
        let cached = rustix::io::preadv2(
            &self.fd,
            &mut [IoSliceMut::new(buf)],
            at,
            ReadWriteFlags::NOWAIT,
        );
        if cached == Ok(buf.len()) {
            return Ok(());
        }
        self.ours.push((at, buf.len() as u64));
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
        // Only whole pages are let go.
        let page = rustix::param::page_size() as u64;
        for (at, len) in &self.ours {
            let from = at / page * page;
            let to = (at + len).next_multiple_of(page);
            let _ = fs::fadvise(&self.fd, from, NonZeroU64::new(to - from), Advice::DontNeed);
        }
    }
}
