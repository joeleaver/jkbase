//! The health check for the data disk, asked by the host (`jkbase_common::disk_check`): one block
//! of a file of the agent's own, beside `volumes/`, is overwritten and synced. A disk that hangs
//! must not hang the answer, so a thread of its own writes and the answer tells what is known now.
//! One write at a time: while one hangs no other is begun, so threads can't pile up.
//!
//! Nothing is made or started before the first question.

use jkbase_common::disk_check::{DISK_ERROR_MAX, DiskAnswer, Finished, Open};
use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// In the root of the data disk, which no tenant's volume shows. Copies of the disk have it too.
const FILE: &CStr = c".jkbase-disk-check";
const BLOCK: usize = 4096;
/// How the file begins, by which it is known as the agent's.
const MARK: &[u8] = b"jkbase disk check. The platform overwrites this file.\n";

type Write = dyn Fn(u64) -> Result<(), Failed> + Send + Sync;

/// Why the block isn't written.
#[derive(Debug, PartialEq)]
struct Failed {
    error: String,
    /// See [`Finished::untried`].
    untried: bool,
}

impl Failed {
    fn untried(error: String) -> Self {
        Self {
            error,
            untried: true,
        }
    }

    /// Before the write. The disk refused it all the same if it is full, read-only or broken.
    fn before(what: &str, e: io::Error) -> Self {
        let disk = [libc::ENOSPC, libc::EDQUOT, libc::EROFS, libc::EIO];
        Self {
            untried: !e.raw_os_error().is_some_and(|code| disk.contains(&code)),
            error: format!("{what}: {e}"),
        }
    }

    /// By the write itself.
    fn at(what: &str, e: io::Error) -> Self {
        Self {
            error: format!("{what}: {e}"),
            untried: false,
        }
    }
}

/// `disk=` is in the query, but not once with a whole number that fits 64 bits.
#[derive(Debug, PartialEq)]
pub(crate) struct NotANumber;

pub(crate) struct DiskCheck {
    /// `None`: no data disk.
    write: Option<Arc<Write>>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    last: Option<Finished>,
    open: Option<(u64, Instant)>,
}

impl State {
    fn finish(&mut self, written: Result<(), Failed>) {
        if let Some((number, since)) = self.open.take() {
            let failed = written.err();
            self.last = Some(Finished {
                number,
                took_ms: millis(since),
                untried: failed.as_ref().is_some_and(|f| f.untried),
                error: failed.map(|f| bounded(f.error)),
            });
        }
    }
}

impl DiskCheck {
    /// Of the disk whose root directory this is, or which couldn't be mounted. The directory is held
    /// open, so that only [`FILE`] itself is ever looked up on a disk its tenant can change.
    pub(crate) fn new(root: Option<io::Result<File>>) -> Self {
        Self::writing(root.map(|root| -> Arc<Write> {
            match root {
                Ok(root) => Arc::new(move |number| write_block(&root, number)),
                Err(e) => Arc::new(move |_| {
                    let error = format!("the data disk isn't mounted: {e}");
                    Err(Failed::untried(error))
                }),
            }
        }))
    }

    fn writing(write: Option<Arc<Write>>) -> Self {
        Self {
            write,
            state: Arc::default(),
        }
    }

    /// Answer the health request's `query`: `None` if it doesn't ask for the disk, or there is none.
    pub(crate) fn asked(&self, query: Option<&str>) -> Result<Option<DiskAnswer>, NotANumber> {
        let Some(write) = &self.write else {
            return Ok(None);
        };
        Ok(number_in(query.unwrap_or(""))?.map(|number| self.ask(write, number)))
    }

    /// Begin the write `number`, unless it is the last one done or another is open. Never waits: the
    /// lock is held only to read and change [`State`].
    fn ask(&self, write: &Arc<Write>, number: u64) -> DiskAnswer {
        let mut state = lock(&self.state);
        let done = state.last.as_ref().is_some_and(|l| l.number == number);
        if state.open.is_none() && !done {
            state.open = Some((number, Instant::now()));
            let (write, shared) = (write.clone(), self.state.clone());
            let thread = std::thread::Builder::new()
                .name("disk-check".into())
                .spawn(move || {
                    let written = write(number);
                    lock(&shared).finish(written);
                });
            if let Err(e) = thread {
                let error = format!("no thread to write with: {e}");
                state.finish(Err(Failed::untried(error)));
            }
        }
        DiskAnswer {
            last: state.last.clone(),
            open: state.open.map(|(number, since)| Open {
                number,
                waited_ms: millis(since),
            }),
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|p| p.into_inner())
}

fn millis(since: Instant) -> u64 {
    since.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn bounded(mut error: String) -> String {
    error.truncate(error.floor_char_boundary(DISK_ERROR_MAX));
    error
}

fn number_in(query: &str) -> Result<Option<u64>, NotANumber> {
    let mut asked = query.split('&').filter_map(|p| match p.split_once('=') {
        Some(("disk", number)) => Some(number),
        None if p == "disk" => Some(""),
        _ => None,
    });
    let Some(number) = asked.next() else {
        return Ok(None);
    };
    // `parse` alone would take a `+`.
    let digits = number.bytes().all(|b| b.is_ascii_digit());
    match number.parse() {
        Ok(n) if digits && asked.next().is_none() => Ok(Some(n)),
        _ => Err(NotANumber),
    }
}

/// Write `number` to the file and have the disk confirm it. May hang for as long as the disk does.
fn write_block(root: &File, number: u64) -> Result<(), Failed> {
    write_block_once(root, number, || ())
}

/// `looked` is called between the look at the file and its opening, for the tests.
fn write_block_once(root: &File, number: u64, looked: impl FnOnce()) -> Result<(), Failed> {
    let file = own_file(root, looked)?;
    let mut block = [0; BLOCK];
    let text = [MARK, format!("{number}\n").as_bytes()].concat();
    block[..text.len()].copy_from_slice(&text);
    file.write_all_at(&block, 0)
        .map_err(|e| Failed::at("write", e))?;
    file.sync_all().map_err(|e| Failed::at("sync", e))
}

/// The agent's file in `root`, made if there is nothing of its name. The tenant can reach the disk's
/// root and put anything there, at any time: whatever isn't the agent's own is neither followed,
/// written, removed nor even opened, as opening alone can block (a FIFO) or act (a device).
fn own_file(root: &File, looked: impl FnOnce()) -> Result<File, Failed> {
    let taken = || Failed::untried("the check's file name is taken by something else".into());
    // `O_PATH` finds without opening.
    let found = match open_at(root, libc::O_PATH) {
        Ok(found) => found,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return open_at(root, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)
                .map_err(|e| Failed::before("create", e));
        }
        Err(e) => return Err(Failed::before("open", e)),
    };
    let md = found.metadata().map_err(|e| Failed::before("open", e))?;
    if !md.is_file() || md.nlink() != 1 || md.len() > BLOCK as u64 {
        return Err(taken());
    }
    looked();
    // The very file just looked at, whatever has its name by now. Not blocking: a lease on it would.
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/proc/self/fd/{}", found.as_raw_fd()))
        .map_err(|e| Failed::before("open", e))?;
    let mut held = Vec::with_capacity(BLOCK + 1);
    (&file)
        .take(BLOCK as u64 + 1)
        .read_to_end(&mut held)
        .map_err(|e| Failed::before("read", e))?;
    if is_own(&held) {
        Ok(file)
    } else {
        Err(taken())
    }
}

/// What the agent's file can hold: its words, or, if its first write was cut short, nothing or only
/// zeros. No more than that: the words are within the first sector, which a disk writes whole or not
/// at all, so there is no beginning of them. Zeros hold nothing that anybody could lose.
fn is_own(held: &[u8]) -> bool {
    held.len() <= BLOCK && (held.starts_with(MARK) || held.iter().all(|b| *b == 0))
}

/// Open [`FILE`] in `root`, never through a link.
fn open_at(root: &File, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let mode: libc::c_uint = 0o600;
    // SAFETY: a live directory fd and a NUL-terminated name; the new fd is owned by the `File` alone.
    unsafe {
        let fd = libc::openat(root.as_raw_fd(), FILE.as_ptr(), flags, mode);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(fd))
    }
}

#[cfg(test)]
pub(crate) mod tests;
