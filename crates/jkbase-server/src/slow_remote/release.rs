//! Freeing a moved object's local segments (design, "Customer objects: `SegmentStore`", and the
//! one-copy risk in "If something goes wrong"). A host may keep ONE remote copy, so once the
//! local segments go, a copy that is gone or damaged is lost data. A swap's local segments are
//! freed only when all of these hold:
//!
//! 1. A CONFIRMED index backup names the swap (its sequence number is at or below `confirmed`).
//!    Until then the local segments are what a restored index would point at.
//! 2. Every copy answers `HEAD` for its exact version with its sealed size (cheap: catches a
//!    copy that is gone).
//! 3. Every copy reads back whole and authenticates: each sealed chunk fetched in
//!    [`VERIFY_WINDOW`] ranged `GET`s and opened under the project's key ([`read_span`]). This
//!    is what catches damage that keeps the size: a provider's checksums only describe what it
//!    was sent (the upload's Content-MD5 and signed SHA-256 already guarantee that), not what it
//!    holds now, and the ETag of a multipart upload isn't a digest of the bytes at all. The cost
//!    is one retrieval of the sealed bytes per moved object, once ($4.06/TB on OVH's IA class).
//!
//! A copy that is gone, the wrong size, or fails authentication puts the object back on its
//! local segments and queues it to move afresh ([`ObjectStore::restore_local`]), logged at
//! `error` and counted. A check the provider wouldn't answer keeps the local segments, and the
//! swap backs off ([`ReleaseRetries`]): a retry costs its retrieval again, so a provider that
//! keeps failing one object must not be read back on every call. After [`MAX_ATTEMPTS`] the
//! swap is given up for this process, loudly ([`SlowStats::release_stuck`]): its object stays
//! local, which is safe, and an operator looks at why. A restart tries it again.
//!
//! A swap whose object was overwritten or deleted since ([`ReleaseCandidate::live`] false) has
//! no live copy to check: its remote segments are garbage the drainer may already have
//! deleted, and its local ones are no copy of anything live. It is freed with no provider
//! request.
//!
//! **Stopping and crashes.** Shutdown's `stop` is checked between swaps: the checks still in
//! flight are dropped (they only read from providers, so they commit nothing), the swaps
//! already checked are freed in one index write, and the call returns without waiting for the
//! rest. A crash at any await is safe: every change is one index commit (`restore_local`,
//! `release_swaps`) that records the segments it retires as garbage before their files are
//! deleted, best effort, so a crash before or during the deletes leaves files the sweeper
//! removes, and never a manifest naming a deleted segment. A swap not yet freed is simply
//! checked again by the next call.

use super::config::SlowTargets;
use super::reader::{SpanError, read_span};
use super::remote_key;
use super::stats::SlowStats;
use anyhow::Result;
use futures_util::StreamExt;
use jkbase_objectstore::{ObjectStore, ReleaseCandidate, RemoteCopy, RestoreOutcome, SegRef};
use jkbase_seal::DataKey;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Swaps checked per [`release_confirmed`] call; the rest wait for the next.
const RELEASE_CHECKS: usize = 10_000;
/// Swaps checked at once. Each holds at most one [`VERIFY_WINDOW`] of sealed bytes.
const CHECKS_IN_FLIGHT: usize = 8;
/// Plaintext bytes read back per provider request while verifying: 64 chunks.
pub(crate) const VERIFY_WINDOW: u64 = 64 * jkbase_seal::layout::CHUNK;
/// A swap whose check failed waits this long before the next, doubling per failure up to
/// [`RETRY_MAX`].
pub(crate) const RETRY_FIRST: u64 = 15 * 60;
pub(crate) const RETRY_MAX: u64 = 24 * 3600;
/// Failed checks of one swap before it is given up: about a day and a half of retries.
pub(crate) const MAX_ATTEMPTS: u32 = 8;

/// Per-swap backoff for one project's store (its swap numbers). Kept by the caller across
/// calls, in memory: a restart starts every swap afresh.
#[derive(Debug, Default)]
pub(crate) struct ReleaseRetries {
    swaps: std::collections::HashMap<u64, Retry>,
}

#[derive(Debug, Clone, Copy)]
struct Retry {
    attempts: u32,
    /// Unix secs before which the swap isn't checked again.
    next: u64,
}

impl ReleaseRetries {
    /// Whether swap `seq` must not be checked at `now`: backing off, or given up.
    fn holds(&self, seq: u64, now: u64) -> bool {
        self.swaps
            .get(&seq)
            .is_some_and(|r| r.attempts >= MAX_ATTEMPTS || now < r.next)
    }

    /// Swap `seq`'s check failed at `now`. True when this failure gives it up.
    fn failed(&mut self, seq: u64, now: u64) -> bool {
        let r = self.swaps.entry(seq).or_insert(Retry {
            attempts: 0,
            next: 0,
        });
        r.attempts += 1;
        let wait = RETRY_FIRST
            .saturating_mul(1u64 << (r.attempts - 1).min(32))
            .min(RETRY_MAX);
        r.next = now.saturating_add(wait);
        r.attempts == MAX_ATTEMPTS
    }

    /// Swaps backing off or given up: they may hold places in a candidate list.
    fn len(&self) -> usize {
        self.swaps.len()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseReport {
    /// Local segments deleted now.
    pub(crate) freed: usize,
    /// Swaps whose copies couldn't be checked this time (a provider error, an unconfigured
    /// target): kept local, retried next call.
    pub(crate) unchecked: usize,
    /// Objects put back on their local segments because a copy was missing or damaged.
    pub(crate) restored: usize,
    /// Swaps freed without a check: their object no longer reads from them.
    pub(crate) superseded: usize,
    /// Swaps not checked this call: backing off after a failed check, or given up.
    pub(crate) held: usize,
    /// Swaps given up by this call ([`MAX_ATTEMPTS`] failed checks).
    pub(crate) given_up: usize,
    /// `stop` ended the call before every swap was checked; the rest wait for the next.
    pub(crate) stopped: bool,
}

/// What [`release_confirmed`] works with besides the project's store.
pub(crate) struct ReleaseCtx<'a> {
    pub(crate) targets: &'a SlowTargets,
    pub(crate) stats: &'a SlowStats,
    /// The project's data key (`keys::reading_key`), to authenticate the copies.
    pub(crate) key: &'a DataKey,
    /// This store's backoff, kept across calls.
    pub(crate) retries: &'a mut ReleaseRetries,
    /// Unix secs.
    pub(crate) now: u64,
    /// Shutdown: checked between swaps (see the module docs).
    pub(crate) stop: &'a CancellationToken,
}

/// Free the local segments displaced by swaps that an off-host index backup names, after the
/// checks in the module docs. `confirmed` is the newest CONFIRMED index-backup sequence for this
/// project (`Store::confirmed_index_seq`); `None` frees nothing.
pub(crate) async fn release_confirmed(
    store: &ObjectStore,
    ctx: ReleaseCtx<'_>,
    confirmed: Option<u64>,
) -> Result<ReleaseReport> {
    let ReleaseCtx {
        targets,
        stats,
        key,
        retries,
        now,
        stop,
    } = ctx;
    let mut report = ReleaseReport::default();
    let Some(seq) = confirmed else {
        return Ok(report);
    };
    // Held swaps may sit at the front: room for them too, so they can't starve the rest.
    let limit = RELEASE_CHECKS + retries.len();
    let candidates = store.release_candidates(seq, limit).await?;
    if candidates.len() < limit {
        // Every candidate is listed: a held swap no longer among them is gone (freed or
        // restored), and its number is never reused by this store.
        let listed: std::collections::HashSet<u64> = candidates.iter().map(|c| c.seq).collect();
        retries.swaps.retain(|s, _| listed.contains(s));
    }
    let mut free = Vec::new();
    let mut to_check: Vec<ReleaseCandidate> = Vec::new();
    for c in candidates {
        if !c.live {
            report.superseded += 1;
            free.push(c.seq);
        } else if retries.holds(c.seq, now) {
            report.held += 1;
        } else {
            to_check.push(c);
        }
    }
    let mut checks = futures_util::stream::iter(to_check)
        .map(|c| async move {
            let check = check_swap(targets, stats, key, &c.remote).await;
            (c.seq, check)
        })
        .buffer_unordered(CHECKS_IN_FLIGHT);
    loop {
        // A swap boundary: stop here, not after the whole list.
        let next = tokio::select! {
            biased;
            () = stop.cancelled() => {
                report.stopped = true;
                break;
            }
            n = checks.next() => n,
        };
        let Some((swap, check)) = next else {
            break;
        };
        if !matches!(check, Check::Unknown) {
            retries.swaps.remove(&swap);
        }
        match check {
            Check::Present => free.push(swap),
            Check::Unknown => {
                report.unchecked += 1;
                if retries.failed(swap, now) {
                    report.given_up += 1;
                    SlowStats::add(&stats.release_stuck, 1);
                    tracing::error!(
                        swap,
                        attempts = MAX_ATTEMPTS,
                        "slow tier: a moved object's copies can't be checked; giving up on \
                         freeing its local segments until the server restarts (the object stays \
                         local)"
                    );
                }
            }
            Check::Missing(segment, why) => {
                SlowStats::add(&stats.provider_missing, 1);
                let outcome = store.restore_local(&segment).await?;
                tracing::error!(%segment, ?outcome, %why,
                    "slow tier: a remote copy is missing or damaged before release; the object stays local");
                if outcome == RestoreOutcome::Restored {
                    report.restored += 1;
                }
            }
        }
    }
    // The checks still in flight only read: dropped, they commit nothing.
    drop(checks);
    if !free.is_empty() {
        report.freed = store.release_swaps(&free, seq).await?;
    }
    Ok(report)
}

enum Check {
    /// Every copy answered with its exact version and sealed size, and read back authentic.
    Present,
    /// This remote segment has a copy that is gone, the wrong size, or damaged.
    Missing(String, String),
    /// Couldn't tell: keep the local segments.
    Unknown,
}

async fn check_swap(
    targets: &SlowTargets,
    stats: &SlowStats,
    key: &DataKey,
    remote: &[SegRef],
) -> Check {
    if remote.is_empty() {
        return Check::Unknown;
    }
    for seg in remote {
        let Some(placement) = &seg.remote else {
            return Check::Unknown;
        };
        for copy in &placement.copies {
            match check_copy(targets, stats, key, seg.size, copy).await {
                Ok(()) => {}
                Err(CopyFault::Missing(why)) => return Check::Missing(seg.id.clone(), why),
                Err(CopyFault::Unknown(why)) => {
                    warn!(target = %copy.target, error = %why, "slow tier: copy check failed");
                    return Check::Unknown;
                }
            }
        }
    }
    Check::Present
}

enum CopyFault {
    Missing(String),
    Unknown(String),
}

/// `HEAD` then a whole read-back of one copy of a `plain`-byte segment.
async fn check_copy(
    targets: &SlowTargets,
    stats: &SlowStats,
    key: &DataKey,
    plain: u64,
    copy: &RemoteCopy,
) -> Result<(), CopyFault> {
    let (Some(target), Some(name)) = (targets.get(&copy.target), remote_key(&copy.object_id))
    else {
        return Err(CopyFault::Unknown(
            "target not configured or copy unnamed".into(),
        ));
    };
    match target.client.head(&name, Some(&copy.version_id)).await {
        Ok(Some(h)) if h.size == copy.sealed_len => {}
        Ok(Some(h)) => {
            return Err(CopyFault::Missing(format!(
                "holds {} bytes, expected {}",
                h.size, copy.sealed_len
            )));
        }
        Ok(None) => return Err(CopyFault::Missing("no such version".into())),
        Err(e) => return Err(CopyFault::Unknown(e.to_string())),
    }
    // Every chunk of the segment, in order. An empty segment is one empty last chunk; reading
    // its (zero) plaintext authenticates nothing, so it is read as the span that holds it.
    if plain == 0 {
        return verify_empty(target, copy, key, stats).await;
    }
    let mut at = 0;
    while at < plain {
        let end = (at + VERIFY_WINDOW).min(plain);
        let read = read_span(target, copy, key, at..end, &AtomicU64::new(0)).await;
        SlowStats::add(&stats.verified_bytes, read.fetched);
        match read.plain {
            Ok(_) => {}
            Err(SpanError::Provider(e)) => return Err(CopyFault::Unknown(e)),
            Err(e @ (SpanError::Gone(_) | SpanError::Corrupt(_))) => {
                return Err(CopyFault::Missing(e.to_string()));
            }
        }
        at = end;
    }
    Ok(())
}

/// The read-back of an empty segment: its one sealed chunk (a tag over no bytes) opened as the
/// object's last.
async fn verify_empty(
    target: &super::config::Target,
    copy: &RemoteCopy,
    key: &DataKey,
    stats: &SlowStats,
) -> Result<(), CopyFault> {
    let (Some(name), Ok(oid)) = (
        remote_key(&copy.object_id),
        jkbase_seal::ObjectId::from_hex(&copy.object_id),
    ) else {
        return Err(CopyFault::Missing("copy has no valid object id".into()));
    };
    let start = copy
        .sealed_len
        .checked_sub(jkbase_seal::layout::TAG)
        .ok_or_else(|| CopyFault::Missing("sealed length shorter than a tag".into()))?;
    let span = jkbase_seal::ChunkSpan {
        sealed_bytes: start..copy.sealed_len,
        first_chunk: 0,
        skip: 0,
        take: 0,
    };
    let received = AtomicU64::new(0);
    let got = target
        .client
        .get_range_counted(
            &name,
            &copy.version_id,
            span.sealed_bytes.clone(),
            &received,
        )
        .await;
    // Billed whether or not the read succeeded.
    SlowStats::add(&stats.verified_bytes, received.load(Ordering::Relaxed));
    let sealed = match got {
        Ok(b) => b,
        Err(e) if e.status().map(|s| s.as_u16()) == Some(404) => {
            return Err(CopyFault::Missing(e.to_string()));
        }
        Err(e) => return Err(CopyFault::Unknown(e.to_string())),
    };
    jkbase_seal::open_span(
        &key.object_key(&oid),
        &oid,
        jkbase_seal::Encoding::None,
        &span,
        copy.sealed_len,
        &sealed,
    )
    .map(|_| ())
    .map_err(|e| CopyFault::Missing(format!("corrupt: {e}")))
}
