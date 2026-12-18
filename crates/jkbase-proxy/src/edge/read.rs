//! Reading a tenant file's bytes under the read limits ([`super::limits`]).
//!
//! **Disk reads are measured, not guessed.** The kernel's per-task I/O accounting
//! (`RUSAGE_THREAD`'s `ru_inblock`) counts the bytes a thread had the disk read, readahead
//! included and page-cache hits excluded, at the moment the thread submits them. Each piece
//! of edge I/O runs on one thread with nothing else between the two readings, and what it
//! read is debited to the project in the same step, so nothing can start a disk read and
//! then go away before paying for it.
//!
//! - **The probe.** Each chunk is first tried with `preadv2(RWF_NOWAIT)` right on the calling
//!   task: it copies what the page cache holds and never waits for the disk. A miss may still
//!   START reading the probe's own range (it is `IOCB_NOWAIT`, not `IOCB_NOIO`; edge files are
//!   opened `POSIX_FADV_RANDOM` in `beneath.rs`, so no further readahead), and that is
//!   measured and debited at once. A project in debt doesn't probe at all, so while it is in
//!   debt it can't reach the disk except through the slow path's wait: at most one probe per
//!   open body lands between the balance crossing zero and the next probe seeing the debt.
//! - **The slow path.** A pool slot of the project's own, a wait (debiting nothing) until the
//!   budget is out of debt, then a job on the edge's pool. The job owns the slot, always runs
//!   once queued, and debits what it read when it finishes, whether or not its caller is
//!   still there.
//! - **Opens and lookups** ([`run_metered`]) work the same way. Their reads are small and
//!   scattered, so each 4 KiB counts as an operation.

use super::EdgeInner;
use super::limits::{ProjectLimits, ReadLimitsConfig, ReadPermit};
use hyper::body::Bytes;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

/// Largest chunk the page-cache probe copies at once.
pub(crate) const CHUNK: usize = 64 * 1024;
/// Largest chunk a read from disk takes at once.
pub(crate) const SLOW_CHUNK: usize = 256 * 1024;
/// Metadata reads are small and scattered: each this many bytes counts as one operation.
const METADATA_OP_BYTES: u64 = 4096;

/// Bytes the disk has read for the calling thread so far: `ru_inblock` (512-byte units).
fn thread_read_bytes() -> u64 {
    // SAFETY: `getrusage` fills the zeroed struct we pass and touches nothing else.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut ru) } != 0 {
        return 0;
    }
    (ru.ru_inblock.max(0) as u64) * 512
}

/// Whether this kernel accounts per-task disk reads (`CONFIG_TASK_IO_ACCOUNTING`, which also
/// provides `/proc/self/io`). Without it every measurement reads 0 and a budget would charge
/// nothing, so the edge refuses to start with a budget set.
pub(crate) fn io_accounting_available() -> bool {
    std::path::Path::new("/proc/self/io").exists()
}

/// Run `f`, then debit to `project` what the disk read for it on this thread: one operation
/// per call, or per `op_bytes` for metadata. The thread must do nothing else in between: a
/// synchronous call, or a whole pool job.
fn measured<T>(
    project: &ProjectLimits,
    cfg: &ReadLimitsConfig,
    op_bytes: Option<u64>,
    f: impl FnOnce() -> T,
) -> T {
    let before = thread_read_bytes();
    let out = f();
    let read = thread_read_bytes().saturating_sub(before);
    if read > 0 {
        let ops = op_bytes.map_or(1, |b| read.div_ceil(b));
        project.debit(cfg, read, ops);
    }
    out
}

/// Up to `want` bytes at `offset`, if the page cache holds them. Never waits for the disk.
/// `Ok(None)` on a miss, or when the kernel can't say without waiting.
fn probe(file: &File, offset: u64, want: usize) -> io::Result<Option<Bytes>> {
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
        // every read takes the slow path. EINTR: the slow way too. Anything else is a real
        // error, which the blocking read will report.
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

/// The fast path, which never waits: up to `want` bytes of `file` at `offset` (at least one)
/// if the page cache holds them, else `None`. A project in debt doesn't probe; whatever a
/// probe has the disk read is debited before this returns.
pub(crate) fn try_cached(
    edge: &EdgeInner,
    project: &ProjectLimits,
    file: &File,
    offset: u64,
    want: usize,
) -> io::Result<Option<Bytes>> {
    let cfg = edge.limits.config();
    if project.in_debt(cfg) {
        return Ok(None);
    }
    measured(project, cfg, None, || probe(file, offset, want))
}

/// The slow path: a project pool slot, a wait (debiting nothing) until the budget is out of
/// debt, then a blocking read on the edge's pool that debits what it read.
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
    project.out_of_debt(edge.limits.config()).await;
    let (inner, limits) = (edge.clone(), project.clone());
    let job = move || {
        measured(&limits, inner.limits.config(), None, || {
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
        })
    };
    edge.pool
        .submit(&project_id, slot, job)
        .await
        .unwrap_or_else(|_| Err(io::Error::other("edge read panicked")))
}

/// Run `f` (opens, lookups, small table reads) on the pool for `project`, once its budget is
/// out of debt, and debit what the disk read for it. `None` if `f` panicked.
pub(crate) async fn run_metered<T: Send + 'static>(
    edge: &Arc<EdgeInner>,
    project_id: &str,
    project: &Arc<ProjectLimits>,
    slot: ReadPermit,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    project.out_of_debt(edge.limits.config()).await;
    let (inner, limits) = (edge.clone(), project.clone());
    let job = move || measured(&limits, inner.limits.config(), Some(METADATA_OP_BYTES), f);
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
    if let Some(b) = try_cached(edge, project, file, offset, want)? {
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
