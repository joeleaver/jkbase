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
//! **Read metering.** #198 charges a slow read's Content-Length at the gate ("bytes
//! served"), before any byte is fetched, because a refusal must come before the status
//! line. The provider bills what we fetch: whole sealed chunks, 16 bytes of tag per 64 KiB,
//! plus a partial chunk at each end. That is at most `2 × 64 KiB + len/4096` more than
//! served. The gate's charge can't see it in time, so the reader reports both through
//! [`ReadMeter`]; the wiring PR charges the difference to the project after the read.

use super::config::SlowTargets;
use super::keys::reading_key;
use super::remote_key;
use super::stats::SlowStats;
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use jkbase_control::store::Store;
use jkbase_objectstore::segments::ByteStream;
use jkbase_objectstore::{RemoteCopy, RemotePlacement, RemoteReader};
use jkbase_seal::{DataKey, Encoding, HostKey, ObjectId};
use std::io;
use std::sync::Arc;

/// Plaintext bytes fetched per provider request: 16 chunks.
pub(crate) const WINDOW: u64 = 16 * jkbase_seal::layout::CHUNK;

/// Told after each window: sealed bytes fetched from the provider, plaintext delivered.
pub(crate) type ReadMeter = Arc<dyn Fn(u64, u64) + Send + Sync>;

/// The remote reader of one project's store.
pub(crate) struct RemoteSegments {
    pub(crate) project_id: String,
    pub(crate) control: Store,
    pub(crate) host: Arc<HostKey>,
    pub(crate) targets: Arc<SlowTargets>,
    pub(crate) stats: Arc<SlowStats>,
    pub(crate) meter: Option<ReadMeter>,
}

/// What one read needs, owned, so the lazy windows can outlive `read`'s borrows.
struct Plan {
    id: String,
    key: DataKey,
    copies: Vec<RemoteCopy>,
    targets: Arc<SlowTargets>,
    stats: Arc<SlowStats>,
    meter: Option<ReadMeter>,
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
        let key = reading_key(&self.control, &self.project_id, &self.host).map_err(|e| {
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
        let name = remote_key(&copy.object_id).ok_or("copy has no valid object id")?;
        let oid = ObjectId::from_hex(&copy.object_id).map_err(|e| e.to_string())?;
        let want = range.end - range.start;
        let span = jkbase_seal::sealed_range(range, copy.sealed_len).map_err(|e| e.to_string())?;
        let sealed = target
            .client
            .get_range(&name, &copy.version_id, span.sealed_bytes.clone())
            .await
            .map_err(|e| e.to_string())?;
        let fetched = sealed.len() as u64;
        SlowStats::add(&self.stats.fetched_bytes, fetched);
        let plain = jkbase_seal::open_span(
            &self.key.object_key(&oid),
            &oid,
            Encoding::None,
            &span,
            copy.sealed_len,
            &sealed,
        )
        .map_err(|e| e.to_string())?;
        if plain.len() as u64 != want {
            return Err(format!("opened {} bytes, wanted {want}", plain.len()));
        }
        if let Some(m) = &self.meter {
            m(fetched, want);
        }
        Ok(Bytes::from(plain))
    }
}
