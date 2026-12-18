//! Reading a tenant file's bytes under the read limits ([`super::limits`]).
//!
//! Each chunk is first tried with `preadv2(RWF_NOWAIT)` right on the calling task: it copies
//! what the page cache already holds and never waits for the disk, so a cached file costs no
//! budget and no trip to the pool. Only a miss takes the slow path: a pool slot of the
//! project's own, a wait until its disk budget is out of debt, then the read debited and
//! queued on the edge's pool in one step.
//!
//! `RWF_NOWAIT` may start reading the probe's own range before it reports the miss (it is
//! `IOCB_NOWAIT`, not `IOCB_NOIO`); edge files are opened `POSIX_FADV_RANDOM` (`beneath.rs`),
//! so no further readahead. A miss then reads and is charged a whole [`SLOW_CHUNK`], which
//! covers that range. Each probe that misses is followed by a charged read before the body
//! probes again, so a project's disk reads stay within its budget.
//!
//! Opens and lookups ([`run_metered`]) can't be priced up front, so each is measured: the
//! bytes its pool thread had the disk read (the kernel's per-thread I/O accounting) are
//! debited when it finishes, on the pool thread, whether or not its caller is still there.

use super::EdgeInner;
use super::limits::{ProjectLimits, ReadPermit};
use hyper::body::Bytes;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

/// Largest chunk the page-cache probe copies at once.
pub(crate) const CHUNK: usize = 64 * 1024;
/// What a miss reads, and is charged, at once.
pub(crate) const SLOW_CHUNK: usize = 256 * 1024;

/// The page-cache probe's outcome.
enum Probe {
    Hit(Bytes),
    /// Not (all) in the page cache, or the kernel can't say without waiting.
    Miss,
}

/// Up to `want` bytes at `offset`, if the page cache holds them. Never waits for the disk.
fn probe(file: &File, offset: u64, want: usize) -> io::Result<Probe> {
    let want = want.min(CHUNK);
    let mut buf = vec![0u8; want];
    let iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: want,
    };
    let Ok(off) = libc::off_t::try_from(offset) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    // SAFETY: `iov` points at `buf`, which outlives the call and is `want` bytes long.
    let n = unsafe { libc::preadv2(file.as_raw_fd(), &iov, 1, off, libc::RWF_NOWAIT) };
    if n < 0 {
        // EAGAIN: a miss. EOPNOTSUPP/EINVAL: a kernel or filesystem without RWF_NOWAIT, so
        // every read is charged. EINTR: try again the slow way. Anything else is a real
        // error, which the blocking read will report.
        return Ok(Probe::Miss);
    }
    let n = n as usize;
    if n == 0 {
        // End of file before the length the answer promised (the file shrank).
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    buf.truncate(n);
    Ok(Probe::Hit(Bytes::from(buf)))
}

/// Up to `want` bytes of `file` at `offset` (at least one) if the page cache holds them, else
/// `None`: the fast path, which never waits.
pub(crate) fn try_cached(file: &File, offset: u64, want: usize) -> io::Result<Option<Bytes>> {
    Ok(match probe(file, offset, want)? {
        Probe::Hit(b) => Some(b),
        Probe::Miss => None,
    })
}

/// The slow path: a project pool slot, a wait until the budget is out of debt, then the read
/// debited and queued in one step (no await between, so a debited read always happens).
pub(crate) async fn read_from_disk(
    edge: Arc<EdgeInner>,
    project_id: Arc<str>,
    project: Arc<ProjectLimits>,
    file: Arc<File>,
    offset: u64,
    want: usize,
) -> io::Result<Bytes> {
    let want = want.min(SLOW_CHUNK);
    let slot = project.read().await;
    let cfg = edge.limits.config();
    project.out_of_debt(cfg).await;
    project.debit(cfg, want as u64, 1);
    let answer = edge.pool.submit(&project_id, slot, move || {
        let mut buf = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            match file.read_at(&mut buf[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        if filled == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.truncate(filled);
        Ok(Bytes::from(buf))
    });
    answer
        .await
        .unwrap_or_else(|_| Err(io::Error::other("edge read panicked")))
}

/// Bytes the disk has read for the calling thread so far: `ru_inblock` (512-byte units) from
/// the kernel's per-task I/O accounting, which counts the reads a thread submits, readahead
/// included, and not page-cache hits.
fn thread_read_bytes() -> u64 {
    // SAFETY: `getrusage` fills the zeroed struct we pass and touches nothing else.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) } != 0 {
        return 0;
    }
    (ru.ru_inblock.max(0) as u64) * 512
}

/// Disk operations charged per measured byte: metadata comes in small blocks, so even one
/// 4 KiB block read counts as an operation.
const MEASURED_OP_BYTES: u64 = 64 * 1024;

/// Run `f` (opens, lookups, small table reads: I/O that can't be priced up front) on the pool
/// for `project`, once its budget is out of debt, and debit what the disk read for it. The
/// measurement and the debit happen on the pool thread, so a caller that gives up still pays.
/// `None` if `f` panicked.
pub(crate) async fn run_metered<T: Send + 'static>(
    edge: &Arc<EdgeInner>,
    project_id: &str,
    project: &Arc<ProjectLimits>,
    slot: ReadPermit,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    project.out_of_debt(edge.limits.config()).await;
    let (inner, limits) = (edge.clone(), project.clone());
    let job = move || {
        let before = thread_read_bytes();
        let out = f();
        let read = thread_read_bytes().saturating_sub(before);
        if read > 0 {
            limits.debit(
                inner.limits.config(),
                read,
                read.div_ceil(MEASURED_OP_BYTES),
            );
        }
        out
    };
    edge.pool.submit(project_id, slot, job).await.ok()
}

/// Up to `want` bytes at `offset`: from the page cache if it has them, else from disk.
pub(crate) async fn read_chunk(
    edge: &Arc<EdgeInner>,
    project_id: &Arc<str>,
    project: &Arc<ProjectLimits>,
    file: &Arc<File>,
    offset: u64,
    want: usize,
) -> io::Result<Bytes> {
    if let Some(b) = try_cached(file, offset, want)? {
        return Ok(b);
    }
    read_from_disk(
        edge.clone(),
        project_id.clone(),
        project.clone(),
        file.clone(),
        offset,
        want,
    )
    .await
}
