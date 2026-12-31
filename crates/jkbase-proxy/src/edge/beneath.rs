//! Opening tenant files on the host (static-edge design, Part A, "Opening tenant files on the
//! host"). This is the edge's security boundary: the tree under a deployment is TENANT input —
//! a raw `POST /deploy` upload can hold symlinks with any target, FIFOs, or device nodes — and
//! the process opening it is the host's proxy.
//!
//! Every open is `openat2` relative to an already-open directory, with `RESOLVE_BENEATH |
//! RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`: the kernel refuses any
//! resolution that leaves that directory, crosses a symlink (anywhere in the path, not just
//! the last component), a `/proc` magic link or a mount. Nothing is checked by path and then
//! reopened by path.
//!
//! Each entry is first opened `O_PATH` (no read access, so opening a FIFO or a device node has
//! no side effect) and `fstat`ed on that descriptor. Only a regular file is then opened for
//! reading, through its own descriptor's `/proc/self/fd` link — the same inode, never a second
//! lookup by name — and checked again (same device and inode, still regular).

use jkbase_common::static_copies::TreeId;
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

/// The resolution rules for every tenant-path open.
const RESOLVE: u64 = libc::RESOLVE_BENEATH
    | libc::RESOLVE_NO_SYMLINKS
    | libc::RESOLVE_NO_MAGICLINKS
    | libc::RESOLVE_NO_XDEV;

/// `struct open_how` (linux/openat2.h). libc's copy is `#[non_exhaustive]`, so it can't be
/// built here; the kernel ABI is these three `u64`s.
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// What a path beneath a directory is.
#[derive(Debug)]
pub(crate) enum Entry {
    /// A regular file, open for reading, and its size.
    File(File, u64),
    /// A directory, open `O_PATH` (usable as the base of further lookups).
    Dir(OwnedFd),
    /// Nothing servable: missing, a non-directory on the way, or another kind of file.
    Missing,
    /// The edge can't tell with certainty — a symlink, a mount crossing, a permission error
    /// or anything unexpected. The VM decides.
    Unsure,
}

/// `openat2(dir, path, flags | O_CLOEXEC)` under [`RESOLVE`].
fn openat2(dir: BorrowedFd<'_>, path: &CString, flags: libc::c_int) -> io::Result<OwnedFd> {
    let how = OpenHow {
        flags: (flags | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE,
    };
    loop {
        // SAFETY: `path` is NUL-terminated and `how` is a live, correctly sized `open_how`;
        // the kernel copies both before returning.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir.as_raw_fd(),
                path.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            // SAFETY: a non-negative return is a new descriptor this process now owns.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) });
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: an all-zero `stat` is a valid value for the kernel to overwrite.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open for the duration of the call and `st` is writable.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn is_type(st: &libc::stat, kind: libc::mode_t) -> bool {
    st.st_mode & libc::S_IFMT == kind
}

/// The relative path for `segments`: each must be one plain name (no `/`, no NUL, not `.` or
/// `..`) — `SitePath` guarantees it, and this refuses anything else rather than trust it. The
/// empty list is the directory itself (`.`).
fn relative<'a>(segments: impl IntoIterator<Item = &'a OsStr>) -> Option<CString> {
    let mut path = Vec::new();
    for seg in segments {
        let b = seg.as_bytes();
        if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') || b.contains(&0) {
            return None;
        }
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(b);
    }
    if path.is_empty() {
        path.push(b'.');
    }
    CString::new(path).ok()
}

/// Look up `segments` beneath `dir`. See the module docs for the rules.
pub(crate) fn lookup<'a>(
    dir: BorrowedFd<'_>,
    segments: impl IntoIterator<Item = &'a OsStr>,
) -> Entry {
    let Some(path) = relative(segments) else {
        return Entry::Unsure;
    };
    // No `O_NOFOLLOW`: with it, `RESOLVE_NO_SYMLINKS` would hand back the trailing symlink
    // itself; without it, any symlink on the path fails the open with `ELOOP`.
    let fd = match openat2(dir, &path, libc::O_PATH) {
        Ok(fd) => fd,
        Err(e) => return refused(&e),
    };
    let Ok(st) = fstat(fd.as_fd()) else {
        return Entry::Unsure;
    };
    if is_type(&st, libc::S_IFDIR) {
        return Entry::Dir(fd);
    }
    if is_type(&st, libc::S_IFLNK) {
        return Entry::Unsure;
    }
    if !is_type(&st, libc::S_IFREG) {
        // A FIFO, socket or device node: never opened for reading. The agent, too, serves
        // only regular files and folders.
        return Entry::Missing;
    }
    match reopen_for_reading(&fd, &st) {
        Some(file) => Entry::File(file, st.st_size as u64),
        None => Entry::Unsure,
    }
}

/// How a refused open maps to an answer. A missing entry, or a file where a folder was
/// needed, is a plain miss — the agent's `canonicalize` fails the same way. A symlink
/// (`ELOOP`), a resolution that would leave the directory or cross a mount (`EXDEV`), and
/// anything else are not certain: the VM decides.
fn refused(e: &io::Error) -> Entry {
    match e.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::ENAMETOOLONG) => Entry::Missing,
        _ => Entry::Unsure,
    }
}

/// Open the regular file behind the `O_PATH` descriptor `fd` for reading, through
/// `/proc/self/fd/<fd>` — a link to that very inode, not a name looked up again — then check
/// it is the same inode and still a regular file.
fn reopen_for_reading(fd: &OwnedFd, st: &libc::stat) -> Option<File> {
    let link = CString::new(format!("/proc/self/fd/{}", fd.as_raw_fd())).ok()?;
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;
    // `O_NOATIME`: a read never queues an atime write (a journal commit on the hard disks)
    // behind the page-cache read on the runtime thread (`read.rs`). Refused (EPERM) unless the server
    // owns the file or has CAP_FOWNER; then without it.
    // SAFETY: `link` is NUL-terminated; a non-negative return is a descriptor we now own.
    let mut raw = unsafe { libc::open(link.as_ptr(), flags | libc::O_NOATIME) };
    if raw < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
        // SAFETY: as above.
        raw = unsafe { libc::open(link.as_ptr(), flags) };
    }
    if raw < 0 {
        return None;
    }
    // SAFETY: `raw` was just returned by `open` and is owned by nothing else.
    let file = unsafe { File::from_raw_fd(raw) };
    // No readahead beyond what is asked for: a read on the pool reads just its chunk, which
    // bounds how far one read can take its project past its budget (`read.rs`), however large
    // the device's readahead window (md RAID's is often MiBs).
    // SAFETY: plain syscall on a descriptor we own; its advice can't affect memory safety.
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
    let again = fstat(file.as_fd()).ok()?;
    (again.st_dev == st.st_dev && again.st_ino == st.st_ino && is_type(&again, libc::S_IFREG))
        .then_some(file)
}

/// Which folder `dir` is (it may be open `O_PATH`).
pub(crate) fn tree_id(dir: BorrowedFd<'_>) -> io::Result<TreeId> {
    let st = fstat(dir)?;
    Ok(TreeId {
        inode: st.st_ino,
        changed: (st.st_ctime, st.st_ctime_nsec),
    })
}

/// Open the directory at `path` (one or more plain components joined by `/`) beneath `dir`,
/// under the same rules. `None` unless it is a directory.
pub(crate) fn open_dir(dir: BorrowedFd<'_>, path: &str) -> Option<OwnedFd> {
    match lookup(dir, path.split('/').map(OsStr::new)) {
        Entry::Dir(fd) => Some(fd),
        _ => None,
    }
}

/// A small platform file directly beneath `dir`: `Ok(None)` when it doesn't exist, `Err` when
/// the edge can't read it with certainty (a symlink, a folder, …). At most `max + 1` bytes are
/// read, so an oversized file reaches the caller's own size check without being read whole.
pub(crate) fn read_small(
    dir: BorrowedFd<'_>,
    name: &str,
    max: usize,
) -> Result<Option<Vec<u8>>, ()> {
    match lookup(dir, [OsStr::new(name)]) {
        Entry::File(file, _) => {
            let mut bytes = Vec::new();
            file.take(max as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(drop)?;
            Ok(Some(bytes))
        }
        Entry::Missing => Ok(None),
        Entry::Dir(_) | Entry::Unsure => Err(()),
    }
}

/// Open a host-owned directory (the hosting root) as the base for [`lookup`]. Its own path is
/// the platform's, so it is opened normally.
pub(crate) fn open_base(path: &std::path::Path) -> io::Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?;
    Ok(file.into())
}
