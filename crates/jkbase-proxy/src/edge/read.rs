//! Reading a tenant file's bytes under the read limits ([`super::limits`]).
//!
//! Each chunk is first tried with `preadv2(RWF_NOWAIT)` right on the calling task: it copies
//! what the page cache already holds and never waits for the disk, so a cached file costs no
//! budget and no trip to the pool. Only a miss takes the slow path: a pool slot of the
//! project's own, a charge to its disk budget, then a blocking read on the edge's pool.
//!
//! `RWF_NOWAIT` may start readahead before it reports the miss (it is `IOCB_NOWAIT`, not
//! `IOCB_NOIO`), so a miss reads and is charged a whole [`SLOW_CHUNK`], at least the readahead
//! the probe can have started. Each probe that misses is followed by a charged read before the
//! body probes again, so a project's disk reads stay within its budget plus one readahead
//! window per open body.

use super::EdgeInner;
use super::limits::ProjectLimits;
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

/// The slow path: a project pool slot, a budget charge, a blocking read on the edge's pool.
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
    project.charge(edge.limits.config(), want as u64).await;
    edge.pool
        .run(&project_id, slot, move || {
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
        .await
        .unwrap_or_else(|| Err(io::Error::other("edge read panicked")))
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
