//! [`RemoteSegments`]: the engine's `RemoteReader` for one project's store. A read of
//! plaintext `[offset, offset + len)` of a remote segment is cut into windows of
//! [`WINDOW`] plaintext bytes, aligned to the object's start, so no chunk is fetched twice
//! and at most one window is held in memory. For each window:
//!
//! 1. `sealed_range` gives the whole chunks that hold it; one ranged `GET` of the copy's
//!    exact version fetches them (`jkbase-s3` refuses a wrong range or length unread).
//! 2. `open_span` authenticates every chunk (key, object id, position, last-chunk flag) and
//!    returns the plaintext. A swapped, cut or altered copy fails here, never reaches a
//!    client.
//! 3. Any failure moves to the next copy, in configured target order. The client has
//!    already retried a retryable provider error (four times, backing off to ~16 s), so a
//!    copy that still fails is given up for this window. Authentication, range and
//!    malformed-object failures are never retried on the same copy.
//!
//! The first window is fetched before `read` returns, so a segment no copy can serve is an
//! error before the client gets a status line (`ObjectBody::open`): a 500 InternalError,
//! never an empty 200. A later window that fails ends the body short of its length.
//! Either way it is logged at `error` and counted ([`SlowStats::read_failures`]).
//!
//! **Read metering.** The front charges a slow read's Content-Length at its gate ("bytes
//! served"), because a refusal must come before the status line. The provider bills what we
//! fetch: whole sealed chunks, 16 bytes of tag per 64 KiB, plus a partial chunk at each end.
//! That is at most `2 × 64 KiB + len/4096` more than served. The gate's charge can't see it in
//! time, so the reader reports both through [`ReadMeter`] and the front charges the difference
//! (`objectstore_service::slow::read_meter`). Bytes fetched from a copy that then failed (a
//! cut, altered or swapped object) are reported too, with nothing delivered: the provider
//! bills them all the same, and a read that fails over costs what both copies sent. Before a
//! read fetches anything the meter may refuse it ([`ReadMeter::admit`]): a read the front's cap
//! would refuse anyway costs no retrieval.
//!
//! **Fair share of the bucket.** Every target is one bucket shared by every project, with one
//! request-rate limit. A project's reads hold at most [`GETS_PER_PROJECT`] provider requests
//! at once (later windows wait their turn), so one tenant's parallel range reads can't spend
//! the rate limit everyone else's reads depend on.

use super::config::{SlowTargets, Target};
use super::keys::reading_key;
use super::remote_key;
use super::stats::SlowStats;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use jkbase_control::backup_keys::BackupKeys;
use jkbase_control::store::Store;
use jkbase_objectstore::segments::ByteStream;
use jkbase_objectstore::{RemoteCopy, RemotePlacement, RemoteReader};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Plaintext bytes fetched per provider request: 16 chunks.
pub(crate) const WINDOW: u64 = 16 * jkbase_seal::layout::CHUNK;

/// Provider requests one project's reads may have in flight at once.
pub(crate) const GETS_PER_PROJECT: usize = 8;

/// The front's view of a project's remote reads.
pub(crate) trait ReadMeter: Send + Sync {
    /// Before a read of `len` plaintext bytes fetches anything. `false` refuses it, unfetched:
    /// the read fails with [`QUOTA_REFUSED`].
    fn admit(&self, len: u64) -> bool;
    /// After each copy fetched from: sealed bytes fetched from the provider, plaintext
    /// delivered (0 when that copy then failed).
    fn fetched(&self, fetched: u64, delivered: u64);
}

/// The error of a read its [`ReadMeter`] refused.
pub(crate) const QUOTA_REFUSED: &str = "slow tier: read refused by the read quota";

/// The remote reader of one project's store.
pub(crate) struct RemoteSegments {
    project_id: String,
    control: Store,
    keys: Arc<BackupKeys>,
    targets: Arc<SlowTargets>,
    stats: Arc<SlowStats>,
    meter: Option<Arc<dyn ReadMeter>>,
    /// This project's share of provider requests ([`GETS_PER_PROJECT`]).
    gets: Arc<tokio::sync::Semaphore>,
}

impl RemoteSegments {
    /// The reader for `project_id`'s store: one per store, so its request cap is the
    /// project's.
    pub(crate) fn new(
        project_id: String,
        control: Store,
        keys: Arc<BackupKeys>,
        targets: Arc<SlowTargets>,
        stats: Arc<SlowStats>,
        meter: Option<Arc<dyn ReadMeter>>,
    ) -> Self {
        Self {
            project_id,
            control,
            keys,
            targets,
            stats,
            meter,
            gets: Arc::new(tokio::sync::Semaphore::new(GETS_PER_PROJECT)),
        }
    }
}

/// What one read needs, owned, so the lazy windows can outlive `read`'s borrows.
struct Plan {
    id: String,
    key: DataKey,
    copies: Vec<RemoteCopy>,
    targets: Arc<SlowTargets>,
    stats: Arc<SlowStats>,
    meter: Option<Arc<dyn ReadMeter>>,
    gets: Arc<tokio::sync::Semaphore>,
    project_id: String,
}

#[async_trait]
impl RemoteReader for RemoteSegments {
    async fn read(
        &self,
        id: &str,
        placement: &RemotePlacement,
        offset: u64,
        len: u64,
    ) -> io::Result<ByteStream> {
        let end = offset
            .checked_add(len)
            .ok_or_else(|| io::Error::other("read range overflows"))?;
        if len == 0 {
            return Ok(Box::pin(futures_util::stream::empty()));
        }
        if let Some(m) = &self.meter
            && !m.admit(len)
        {
            return Err(io::Error::other(QUOTA_REFUSED));
        }
        let key =
            reading_key(&self.control, &self.project_id, &self.keys.host_key).map_err(|e| {
                self.fail(id, &format!("{e:#}"));
                io::Error::other("slow tier: no key for this project")
            })?;
        // Configured targets only, in their order: a copy at a target no longer configured
        // has no client to read it with.
        let mut copies: Vec<(usize, RemoteCopy)> = placement
            .copies
            .iter()
            .filter_map(|c| self.targets.rank(&c.target).map(|r| (r, c.clone())))
            .collect();
        copies.sort_by_key(|(r, _)| *r);
        let plan = Arc::new(Plan {
            id: id.to_string(),
            key,
            copies: copies.into_iter().map(|(_, c)| c).collect(),
            targets: self.targets.clone(),
            stats: self.stats.clone(),
            meter: self.meter.clone(),
            gets: self.gets.clone(),
            project_id: self.project_id.clone(),
        });
        let first_end = window_end(offset, end);
        let first = plan.window(offset..first_end).await?;
        let rest = futures_util::stream::try_unfold(
            (plan, first_end, end),
            |(plan, at, end)| async move {
                if at >= end {
                    return Ok(None);
                }
                let next = window_end(at, end);
                let bytes = plan.window(at..next).await?;
                Ok(Some((bytes, (plan, next, end))))
            },
        );
        Ok(Box::pin(
            futures_util::stream::once(async { Ok(first) }).chain(rest),
        ))
    }
}

impl RemoteSegments {
    fn fail(&self, id: &str, why: &str) {
        SlowStats::add(&self.stats.read_failures, 1);
        tracing::error!(project = %self.project_id, segment = %id, error = %why,
            "slow tier: remote read failed");
    }
}

/// The end of the window starting at `at`: the next multiple of [`WINDOW`], or `end`.
fn window_end(at: u64, end: u64) -> u64 {
    ((at / WINDOW + 1) * WINDOW).min(end)
}

impl Plan {
    /// Plaintext `range` from the first copy that serves it whole and authentic.
    async fn window(&self, range: std::ops::Range<u64>) -> io::Result<Bytes> {
        let mut why = String::from("no configured target holds a copy");
        for (i, copy) in self.copies.iter().enumerate() {
            match self.read_copy(copy, range.clone()).await {
                Ok(b) => {
                    if i > 0 {
                        SlowStats::add(&self.stats.read_failovers, 1);
                    }
                    return Ok(b);
                }
                Err(e) => {
                    tracing::warn!(project = %self.project_id, segment = %self.id,
                        target = %copy.target, error = %e, "slow tier: copy unreadable, trying the next");
                    why = e;
                }
            }
        }
        SlowStats::add(&self.stats.read_failures, 1);
        tracing::error!(project = %self.project_id, segment = %self.id, error = %why,
            "slow tier: no copy could serve a read");
        Err(io::Error::other("slow tier: no remote copy could be read"))
    }

    async fn read_copy(
        &self,
        copy: &RemoteCopy,
        range: std::ops::Range<u64>,
    ) -> Result<Bytes, String> {
        let target = self
            .targets
            .get(&copy.target)
            .ok_or("target not configured")?;
        let received = AtomicU64::new(0);
        // Dropped before the read reports (the request aborted it: a delete draining the
        // project, a client gone): what the provider already sent is reported all the same.
        let mut unreported = Unreported {
            plan: self,
            received: &received,
            armed: true,
        };
        let read = {
            // Never closed, so acquiring only waits.
            let _turn = self.gets.acquire().await.map_err(|e| e.to_string())?;
            read_span(target, copy, &self.key, range, &received).await
        };
        unreported.armed = false;
        if read.fetched > 0 {
            SlowStats::add(&self.stats.fetched_bytes, read.fetched);
        }
        let delivered = read.plain.as_ref().map_or(0, |b| b.len() as u64);
        if let Some(m) = &self.meter
            && read.fetched > 0
        {
            m.fetched(read.fetched, delivered);
        }
        read.plain.map_err(|e| e.to_string())
    }
}

/// Reports a dropped read's bytes received as fetched, nothing delivered: the provider bills
/// them. Inside a request the report goes to its scope (a task-local future drops its inner
/// future with the task-local still set), which the front settles after the request ends.
struct Unreported<'a> {
    plan: &'a Plan,
    received: &'a AtomicU64,
    armed: bool,
}

impl Drop for Unreported<'_> {
    fn drop(&mut self) {
        let n = self.received.load(Ordering::Relaxed);
        if !self.armed || n == 0 {
            return;
        }
        SlowStats::add(&self.plan.stats.fetched_bytes, n);
        if let Some(m) = &self.plan.meter {
            m.fetched(n, 0);
        }
    }
}

/// Why a ranged read of one copy failed.
#[derive(Debug)]
pub(crate) enum SpanError {
    /// The provider has no such version (404).
    Gone(String),
    /// The provider wouldn't answer, or answered something that isn't the range asked for
    /// (refused, timed out, wrong range): it says nothing about the stored bytes.
    Provider(String),
    /// The bytes came back and failed authentication, or the copy's record can't name or
    /// place them: this copy can't serve the segment.
    Corrupt(String),
}

impl std::fmt::Display for SpanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone(e) => write!(f, "gone: {e}"),
            Self::Provider(e) => write!(f, "provider: {e}"),
            Self::Corrupt(e) => write!(f, "corrupt: {e}"),
        }
    }
}

/// What one ranged read of one copy got: the plaintext, or why not, and the sealed bytes the
/// provider sent either way (what it bills), a read refused part-way included.
pub(crate) struct SpanRead {
    pub(crate) plain: Result<Bytes, SpanError>,
    pub(crate) fetched: u64,
}

/// Plaintext `range` (non-empty, inside the segment) of `copy` at `target`: one ranged `GET`
/// of the copy's exact version for the whole chunks that hold it, every chunk authenticated.
/// Shared by reads and by the release check's read-back (`release`). Each body byte is added
/// to `received` as it arrives, so a caller whose read is dropped still knows what was sent.
pub(crate) async fn read_span(
    target: &Target,
    copy: &RemoteCopy,
    key: &DataKey,
    range: std::ops::Range<u64>,
    received: &AtomicU64,
) -> SpanRead {
    let fail = |e: SpanError| SpanRead {
        plain: Err(e),
        fetched: 0,
    };
    let Some(name) = remote_key(&copy.object_id) else {
        return fail(SpanError::Corrupt("copy has no valid object id".into()));
    };
    let oid = match ObjectId::from_hex(&copy.object_id) {
        Ok(o) => o,
        Err(e) => return fail(SpanError::Corrupt(e.to_string())),
    };
    let want = range.end - range.start;
    let span = match jkbase_seal::sealed_range(range, copy.sealed_len) {
        Ok(s) => s,
        Err(e) => return fail(SpanError::Corrupt(e.to_string())),
    };
    let got = target
        .client
        .get_range_counted(&name, &copy.version_id, span.sealed_bytes.clone(), received)
        .await;
    let fetched = received.load(Ordering::Relaxed);
    let sealed = match got {
        Ok(b) => b,
        Err(e) if e.status().map(|s| s.as_u16()) == Some(404) => {
            return SpanRead {
                plain: Err(SpanError::Gone(e.to_string())),
                fetched,
            };
        }
        Err(e) => {
            return SpanRead {
                plain: Err(SpanError::Provider(e.to_string())),
                fetched,
            };
        }
    };
    let plain = jkbase_seal::open_span(
        &key.object_key(&oid),
        &oid,
        Encoding::None,
        &span,
        copy.sealed_len,
        &sealed,
    )
    .map_err(|e| SpanError::Corrupt(e.to_string()))
    .and_then(|plain| {
        if plain.len() as u64 != want {
            return Err(SpanError::Corrupt(format!(
                "opened {} bytes, wanted {want}",
                plain.len()
            )));
        }
        Ok(Bytes::from(plain))
    });
    SpanRead { plain, fetched }
}
