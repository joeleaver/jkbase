//! The one door to tenant bytes on the host's disk (design, "Reading without stalling"; card
//! 1d). Every disk read the edge does for a project (opens, lookups, table reads, file bytes)
//! happens inside [`charged`], which measures what the disk read and debits it to that project
//! before returning. Callers don't remember to charge; they can't reach a tenant byte any other
//! way:
//!
//! - the hosting root's descriptor is lent only against a [`Disk`] ([`HostingRoot::fd`]), and
//!   so every tenant descriptor is opened inside [`charged`];
//! - a [`TenantFile`] reads only against a [`Disk`];
//! - a [`Disk`] exists only inside [`charged`], lent to its closure for the call, so neither it
//!   nor a descriptor borrowed through it outlives the measurement.
//!
//! **Measured, not guessed.** `getrusage(RUSAGE_THREAD)`'s `ru_inblock` counts the bytes the
//! disk read for the calling thread (readahead included, page-cache hits excluded) when the
//! thread submits them, so a read counts whether or not anyone waits for it. [`charged`] runs
//! its closure synchronously, with nothing else on the thread between the two readings, and
//! debits in the same step: there is no await at which a visitor who goes could skip the debit.
//! If the kernel won't say what was read, the project is charged a full second of its budget
//! (fail closed). Without per-task I/O accounting every reading is 0, so the edge refuses to
//! start with a budget set ([`accounting_available`]).

use super::limits::ProjectLimits;
use hyper::body::Bytes;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Once;
use tracing::warn;

/// What a measured read counts as in the project's operations budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Charge {
    /// File bytes: one contiguous read, one operation.
    Data,
    /// Opens, lookups, small table reads: scattered blocks, so each 4 KiB is an operation.
    Metadata,
}

/// Metadata reads are small and scattered: each this many bytes counts as one operation.
const METADATA_OP_BYTES: u64 = 4096;

/// Leave to read a tenant's files, lent only by [`charged`] for the length of one call.
pub(crate) struct Disk {
    _private: (),
}

/// Run `f` with leave to read the disk, then debit to `project` what the disk read for it on
/// this thread. `f` must not hand the thread to anything else (no await: it is synchronous).
/// The debit is a drop guard's, so a panic in `f` (which the pool catches) still pays.
pub(crate) fn charged<T>(project: &ProjectLimits, kind: Charge, f: impl FnOnce(&Disk) -> T) -> T {
    let _meter = Meter {
        project,
        kind,
        before: thread_read_bytes(),
    };
    f(&Disk { _private: () })
}

/// Debits, when dropped on the thread that made it, what the disk read since it was made.
struct Meter<'a> {
    project: &'a ProjectLimits,
    kind: Charge,
    before: io::Result<u64>,
}

impl Drop for Meter<'_> {
    fn drop(&mut self) {
        match (&self.before, thread_read_bytes()) {
            (Ok(before), Ok(after)) => {
                let read = after.saturating_sub(*before);
                if read > 0 {
                    let ops = match self.kind {
                        Charge::Data => 1,
                        Charge::Metadata => read.div_ceil(METADATA_OP_BYTES),
                    };
                    self.project.debit(read, ops);
                }
            }
            _ => self.project.debit_unmeasured(),
        }
    }
}

/// Bytes the disk has read for the calling thread so far: `ru_inblock` (512-byte units).
fn thread_read_bytes() -> io::Result<u64> {
    // SAFETY: `getrusage` fills the zeroed struct we pass and touches nothing else.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((ru.ru_inblock.max(0) as u64) * 512)
}

/// Whether this kernel accounts per-task disk reads (`CONFIG_TASK_IO_ACCOUNTING`, which also
/// provides `/proc/self/io`). Without it every measurement reads 0.
pub(crate) fn accounting_available() -> bool {
    std::path::Path::new("/proc/self/io").exists() && thread_read_bytes().is_ok()
}

/// The hosting root, opened once at startup. Its descriptor is lent only inside [`charged`].
pub(crate) struct HostingRoot(OwnedFd);

impl HostingRoot {
    pub(crate) fn new(fd: OwnedFd) -> Self {
        Self(fd)
    }

    pub(crate) fn fd<'a>(&'a self, _disk: &'a Disk) -> BorrowedFd<'a> {
        self.0.as_fd()
    }
}

/// A tenant file the edge opened (inside [`charged`]) to serve. It reads only inside
/// [`charged`] too; asking the page cache what it holds ([`TenantFile::is_cached`]) is free.
#[derive(Debug)]
pub(crate) struct TenantFile(File);

/// `cachestat(2)` (Linux 6.5), number 451 on every architecture; `libc` lacks it for x86_64.
const SYS_CACHESTAT: libc::c_long = 451;

#[repr(C)]
struct CachestatRange {
    off: u64,
    len: u64,
}

#[repr(C)]
#[derive(Default)]
struct Cachestat {
    nr_cache: u64,
    nr_dirty: u64,
    nr_writeback: u64,
    nr_evicted: u64,
    nr_recently_evicted: u64,
}

impl TenantFile {
    pub(crate) fn new(file: File) -> Self {
        Self(file)
    }

    /// Whether every page of `[offset, offset + len)` is in the page cache, by `cachestat(2)`:
    /// a lookup in the cache's index that never starts a disk read. `false` when the kernel
    /// can't say (before 6.5, or `EPERM`: it answers only a caller that owns the file or could
    /// write it, which the root server always may); then every read takes the pool, correctly
    /// if more slowly, and that is logged once.
    pub(crate) fn is_cached(&self, offset: u64, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        // SAFETY: `sysconf` reads a constant.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
        let pages = (offset + len as u64 - 1) / page - offset / page + 1;
        let range = CachestatRange {
            off: offset,
            len: len as u64,
        };
        let mut stat = Cachestat::default();
        // SAFETY: both pointers are to live `repr(C)` structs of the kernel's layout; flags 0.
        let rc = unsafe {
            libc::syscall(
                SYS_CACHESTAT,
                self.0.as_raw_fd(),
                &range as *const CachestatRange,
                &mut stat as *mut Cachestat,
                0u32,
            )
        };
        if rc != 0 {
            static WARNED: Once = Once::new();
            let e = io::Error::last_os_error();
            WARNED.call_once(|| {
                warn!(
                    target: "static_edge",
                    error = %e,
                    "cachestat unavailable: cached reads take the read pool"
                )
            });
            return false;
        }
        stat.nr_cache >= pages
    }

    /// Fill `buf` from `offset` as far as the file goes (short only at its end).
    pub(crate) fn read_at(&self, _disk: &Disk, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.0.read_at(&mut buf[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(filled)
    }

    /// Up to `want` bytes at `offset` with `preadv2(RWF_NOWAIT)`: copied from the page cache,
    /// never waiting for the disk. `Ok(None)` when the kernel can't answer without waiting.
    /// On a miss `RWF_NOWAIT` may still START a disk read (it is `IOCB_NOWAIT`, not
    /// `IOCB_NOIO`): callers ask [`Self::is_cached`] first, and [`charged`] pays for the rest.
    pub(crate) fn read_nowait(
        &self,
        _disk: &Disk,
        offset: u64,
        want: usize,
    ) -> io::Result<Option<Bytes>> {
        let mut buf = vec![0u8; want];
        let iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: want,
        };
        let Ok(off) = libc::off_t::try_from(offset) else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        // SAFETY: `iov` points at `buf`, which outlives the call and is `want` bytes long.
        let n = unsafe { libc::preadv2(self.0.as_raw_fd(), &iov, 1, off, libc::RWF_NOWAIT) };
        if n < 0 {
            // EAGAIN: not all cached after all. EOPNOTSUPP/EINVAL: no RWF_NOWAIT here. EINTR:
            // try the slow way. A real error, the blocking read reports.
            return Ok(None);
        }
        let n = n as usize;
        if n == 0 {
            // End of file before the length the answer promised (the file shrank).
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.truncate(n);
        Ok(Some(Bytes::from(buf)))
    }
}
