//! Reading a tenant file's bytes under the read limits ([`super::limits`]). What is charged,
//! and how, is [`super::disk`]'s alone: every read below happens inside `disk::charged`, so
//! this module decides only WHERE a read runs.
//!
//! - **The fast path** runs on the calling task and never touches the disk on purpose:
//!   `cachestat(2)` first says whether the page cache holds every page of the chunk (a lookup,
//!   no I/O), and only then is it copied, with `preadv2(RWF_NOWAIT)` so a page evicted in
//!   between can't make the task wait. A miss goes to the slow path having read nothing. (A
//!   bare `RWF_NOWAIT` probe would START a disk read for a miss before giving up, outside the
//!   pool's queue depth and turns.) A project in debt doesn't take the fast path at all.
//! - **The slow path** is a pool slot of the project's own and a job on the edge's pool
//!   ([`super::pool`]), which waits (debiting nothing) until the budget is out of debt, then
//!   runs and pays for what it read whether or not its caller is still there.
//!
//! **How far past zero a project's debt can go.** The pool admits a job only out of debt and
//! debits it when it has run, so at most [`ReadLimitsConfig::reads_per_project`] jobs pass the
//! wait before the first one's debit lands. For file data that is 4 × [`SLOW_CHUNK`] (1 MiB,
//! files are opened `POSIX_FADV_RANDOM` so there is no readahead), about 30 ms of the default
//! budget. A resolution is not bounded that tightly: the first ones of a deployment read its
//! tables and look up each site its `_sites.json` names before they are debited, so 4 cold ones
//! can owe seconds (still paid, by the project alone). The tables are then kept
//! ([`super::tables`]), and each later one looks up a file or a few. The fast path reads the disk only if a page is evicted between `cachestat`
//! and the copy (or carries another reader's readahead mark), each time at most a [`CHUNK`]
//! plus a readahead window, charged at once, and only past a check that the project is out of
//! debt: so at most one such read per runtime thread at a time.
//!
//! [`ReadLimitsConfig::reads_per_project`]: super::limits::ReadLimitsConfig::reads_per_project

use super::EdgeInner;
use super::disk::{self, Charge, TenantFile};
use super::limits::ProjectLimits;
use super::pool::ReadPool;
use hyper::body::Bytes;
use std::io;
use std::sync::Arc;

/// Largest chunk the fast path copies at once.
pub(crate) const CHUNK: usize = 64 * 1024;
/// Largest chunk a read on the pool takes at once.
pub(crate) const SLOW_CHUNK: usize = 256 * 1024;

/// The fast path, which never waits: up to `want` bytes of `file` at `offset` (at least one)
/// if the page cache holds them all, else `None`. A project in debt doesn't take it.
pub(crate) fn try_cached(
    project: &ProjectLimits,
    file: &TenantFile,
    offset: u64,
    want: usize,
) -> io::Result<Option<Bytes>> {
    let room = project.room(want.min(CHUNK));
    let want = room.size();
    if project.in_debt() || !file.is_cached(offset, want) {
        return Ok(None);
    }
    let read = disk::charged(project, Charge::Data, |d| file.read_nowait(d, offset, want))?;
    Ok(read.map(|chunk| room.hold(chunk)))
}

/// [`read_in_pool`] on the edge's own pool.
pub(crate) async fn read_from_disk(
    edge: Arc<EdgeInner>,
    project_id: Arc<str>,
    project: Arc<ProjectLimits>,
    file: Arc<TenantFile>,
    offset: u64,
    want: usize,
) -> io::Result<Bytes> {
    read_in_pool(edge.pool.clone(), project_id, project, file, offset, want).await
}

/// The slow path: a project pool slot, then a read on `pool` once the budget is out of debt,
/// paid for by measurement.
pub(crate) async fn read_in_pool(
    pool: Arc<ReadPool>,
    project_id: Arc<str>,
    project: Arc<ProjectLimits>,
    file: Arc<TenantFile>,
    offset: u64,
    want: usize,
) -> io::Result<Bytes> {
    let slot = project.read().await;
    // The job's own, so that a caller who goes away doesn't give back what it still takes.
    let room = project.room(want.min(SLOW_CHUNK));
    let job = move |d: &disk::Disk| {
        let mut buf = vec![0u8; room.size()];
        let filled = file.read_at(d, &mut buf, offset)?;
        if filled == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.truncate(filled);
        Ok(room.hold(Bytes::from(buf)))
    };
    pool.run(&project_id, slot, Charge::Data, job)
        .await
        .unwrap_or_else(|| Err(io::Error::other("edge read panicked")))
}

/// Up to `want` bytes at `offset`: from the page cache if it has them, else from disk.
pub(crate) async fn read_chunk(
    edge: &Arc<EdgeInner>,
    project_id: &Arc<str>,
    project: &Arc<ProjectLimits>,
    file: &Arc<TenantFile>,
    offset: u64,
    want: usize,
) -> io::Result<Bytes> {
    if let Some(b) = try_cached(project, file, offset, want)? {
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
