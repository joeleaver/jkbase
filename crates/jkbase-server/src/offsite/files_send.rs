//! Sending a project's local object-store files off-host (docs/cold-storage-tier-design.md,
//! "The life of a copy"): each queued version's segments, one sealed file each, then naming
//! the version in the engine. The index copies that make them restorable are
//! [`super::files_copy`]'s; this only gets the bytes there, under the limit, crash-safe. Every
//! project's local files are sent: the object store is always backed up, opted in or not
//! (`offsite_backup` gates only the data disks).
//!
//! Per project pass, under its write gate (`try_enter`: never waits, never enters while a
//! delete drains or is queued, and lets go at once when one starts draining, at any step):
//!
//! 1. The generation is read under the gate before any data is taken (P0-KEY-2), and only a
//!    confirmed data key seals (P0-KEY-1, [`sealing_key`]): a missing one is minted and
//!    the project waits for the round's control-store copy to confirm it.
//! 2. Uploads a dead sender left pending are resolved at the provider ([`files_resolve`]), a
//!    bounded batch per pass. On the incarnation's first pass in this process the engine's
//!    sent files are swept, a bounded page at a time ([`files_ledger::sweep_page`]): what a
//!    crash left uncounted reaches the tail, and nothing is sent until the sweep is done.
//!    Versions let go of while live are released once they no longer are. Then the outbox
//!    goes to the ledger ([`files_ledger`]).
//! 3. Versions oldest change first. Each books its sealed bytes against its owner's limit
//!    BEFORE the first byte; a refusal ends the pass, as skipping to younger versions would
//!    starve the oldest. Each segment gets a fresh random file id (`o/<ObjectId>`, never the
//!    segment id), journalled with its sealed size before its first byte, and is sealed
//!    unencoded (exact size up front, no compression side channel) and streamed from a pinned
//!    local read.
//!    A version whose bytes can't be read here ([`send_version`]) stops no other: it is marked
//!    in its row, keeps its place and is passed over, to be tried again an hour later at the
//!    earliest, a bounded number in vain a pass ([`Retries`]). It is read whole first
//!    ([`unreadable`]): only if that goes well does its mark end, and it is one like any other, a
//!    refusal included. Each pass marks what it finds, so one that ends among such files leaves
//!    fewer for the next, and every good one is reached: a pass whose time went on retries in vain
//!    still tries one version more. Any other failure is taken for the provider's, and three in a
//!    row end the pass.
//! 4. The engine names the version only if it still may (`born <= change`, newer than the
//!    named one, not remote), in the commit that records its last segment as sent. Then the
//!    outbox goes to the ledger, then the named total, and with it the booking is given back.
//!    A version let go of unnamed (a delete's drain, an error, bytes unreadable or reclaimed by
//!    an overwrite) has its files counted first ([`files_ledger::let_go`], P0-LED-2); if that
//!    fails the booking is kept.
//! 5. A file's commits are paid for ([`FilesCtx::file_charge`]). A file of one segment costs four,
//!    each flushed to disk, however small it is, and the read limit alone counts next to nothing
//!    for a small one. So each version tried counts a fixed amount against that limit too, and is
//!    waited for before the next: once it is settled, so no booking, pin or upload waits. One that
//!    turned out gone costs nothing, nor does a marked file read again in vain (those are few a
//!    pass). By the version, not the segment: each further segment costs two commits more, but
//!    all but the last hold 5 MiB at least, read three times under the same limit.
//!
//! **Who sends.** One sender, on the off-host job's own low-priority thread, one pass at a
//! time, beside the database and index copies ([`super::lanes`]); reservations are reset at its start
//! ([`FilesState`]). Whose pass is next is [`super::files_round`]'s to say.

//! [`sealing_key`]: crate::slow_remote::keys::sealing_key

use super::copy_turns::Turns;
use super::files_ledger::{Held, SWEEP, hand_over, hand_over_sent, let_go, sweep_page};
use super::files_resolve::{Resolved, resolve};
use super::now_unix;
pub(crate) use super::send_version::sent_segment;
use super::send_version::{Retries, Sent, sealed_bytes, send_version, unreadable};
use crate::objectstore_service::ObjectStoreService;
use anyhow::{Context, Result};
use jkbase_backup::Sender;
use jkbase_common::backup::WaitingWhy;
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::{LedgerOwner, Store};
use jkbase_objectstore::{BackupJob, ObjectStore};
use jkbase_seal::DataKey;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;
use tracing::warn;

/// Versions read from the queue per index read.
const BATCH: usize = 64;
/// Versions failing in a row that end a pass: the provider is likely down.
const MAX_FAILURES_IN_A_ROW: u64 = 3;
/// Versions let go of while live, per incarnation, kept to release once they no longer are;
/// past it the incarnation is swept again instead.
const MAX_LOOSE: usize = 256;

/// How much one owner's turn may do before the next owner's, its projects' passes together, so
/// also the most one pass may. Checked between versions: one already sending finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SendLimits {
    pub(crate) versions: u64,
    /// Sealed bytes sent.
    pub(crate) bytes: u64,
    pub(crate) wall: Duration,
    /// Longest one round's turns take, all owners together; the next round resumes after.
    pub(crate) round: Duration,
    /// Sent files per page of a sweep: [`SWEEP`], smaller in tests.
    pub(crate) sweep: usize,
}

impl SendLimits {
    /// What `pass` left of the turn, `took` long so far; `None` if any of it is used up.
    pub(super) fn after(self, pass: &SendReport, turn: Self, took: Duration) -> Option<Self> {
        let left = Self {
            versions: self.versions.saturating_sub(pass.tried),
            bytes: self.bytes.saturating_sub(pass.bytes),
            wall: turn.wall.saturating_sub(took),
            ..turn
        };
        (left.versions > 0 && left.bytes > 0 && !left.wall.is_zero()).then_some(left)
    }
}

impl Default for SendLimits {
    fn default() -> Self {
        Self {
            versions: 1_000,
            bytes: 4 << 30,
            wall: Duration::from_secs(5 * 60),
            round: Duration::from_secs(30 * 60),
            sweep: SWEEP,
        }
    }
}

/// The incarnation a pass sends for: read under the gate, carried by every ledger write so a
/// stale pass can't book onto a recreated slug.
#[derive(Debug, Clone)]
pub(crate) struct Incarnation {
    pub(crate) id: String,
    pub(crate) generation: String,
    pub(crate) tenant: Option<String>,
}

impl Incarnation {
    pub(crate) fn owner(&self) -> LedgerOwner<'_> {
        LedgerOwner::of(self.tenant.as_deref(), &self.id)
    }

    pub(super) fn tag(&self) -> String {
        format!("{}\0{}", self.id, self.generation)
    }
}

/// What a pass needs besides the project's store.
#[derive(Clone, Copy)]
pub(crate) struct FilesCtx<'a> {
    pub(crate) control: &'a Store,
    pub(crate) sender: &'a Sender,
    pub(crate) limits: SendLimits,
    /// Bytes each version counts against the sender's read limit besides those read, for the disk
    /// writes its commits cost.
    pub(crate) file_charge: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SendReport {
    pub(crate) resolved: Resolved,
    /// Versions begun, however they ended.
    pub(crate) tried: u64,
    pub(crate) named: u64,
    /// Files sent, and their sealed bytes, whether or not their version could be named yet.
    pub(crate) files: u64,
    pub(crate) bytes: u64,
    /// Versions a tenant's change made unnameable mid-send: their files went to the outbox.
    pub(crate) stale: u64,
    /// Versions that failed to send, but for unreadable ones.
    pub(crate) failed: u64,
    /// Live versions whose bytes couldn't be read here, or weren't those stored.
    pub(crate) unreadable: u64,
    /// Those of them that weren't.
    pub(crate) altered: u64,
    /// Of `named`, those nothing recorded could be checked against.
    pub(crate) unchecked: u64,
    /// The owner's limit refused the next version, of this many sealed bytes.
    pub(crate) refused: Option<u64>,
    /// The pass's limits ended it with more to send, sweep or resolve. What it did stays done;
    /// whether another would do better is [`SendReport::stalled`]'s to say.
    pub(crate) cut: bool,
    /// A delete began draining the project.
    pub(crate) interrupted: bool,
    /// The ledger's tail or named total moved: its control-store copy is due.
    pub(crate) ledger: bool,
}

impl SendReport {
    /// Cut with nothing to show but failed uploads: another pass this round would only fail
    /// again. One cut while it swept or resolved never is, as it came to no upload. Uploads
    /// resolved as not there, or no use, are none the fewer to send: each failed try leaves
    /// one, so counting them would keep a stalled provider's pass going. Nor are files found
    /// unreadable progress in sending any: they are marked, so the next round starts past them.
    pub(super) fn stalled(&self) -> bool {
        let further = self.resolved.finished + self.named + self.stale + self.files > 0;
        self.cut && self.failed > 0 && !further
    }

    /// What kept files waiting that a mere turn wouldn't have sent. Which are unreadable the
    /// engine knows itself.
    pub(super) fn held_up(&self) -> Option<WaitingWhy> {
        if self.refused.is_some() {
            Some(WaitingWhy::LimitReached)
        } else {
            (self.failed > 0).then_some(WaitingWhy::SendingFailing)
        }
    }
}

/// The sender's memory across rounds.
#[derive(Default)]
pub(crate) struct FilesState {
    pub(super) started: bool,
    /// Incarnations ([`Incarnation::tag`]) swept this process.
    pub(super) settled: HashSet<String>,
    /// Where an unfinished sweep resumes, by incarnation.
    sweeps: HashMap<String, String>,
    /// Versions let go of while live, by incarnation: their files stay for the retry, and go
    /// to the outbox once the version is neither live nor named.
    loose: HashMap<String, Vec<BackupJob>>,
    /// Whose turn is next. Nothing is ever half done: its places stay empty.
    pub(super) turns: Turns<()>,
}

/// What a pass's first steps (module docs, step 2) found.
struct Prepared {
    resolved: Resolved,
    ledger: bool,
    /// Nothing is left to resolve or sweep: versions may be sent.
    ready: bool,
}

/// Step 2: resolve, sweep, release, hand over. Cut anywhere by a delete's drain: each step is
/// one engine or ledger write, and what a cut leaves uncounted the delete counts.
async fn prepare(
    ctx: FilesCtx<'_>,
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    state: &mut FilesState,
) -> Result<Prepared> {
    let resolved = resolve(ctx.control, ctx.sender, store, inc, key)
        .await
        .context("resolving pending uploads")?;
    let mut ledger = resolved.counted > 0;
    let tag = inc.tag();
    if !state.settled.contains(&tag) {
        let began = Instant::now();
        let mut after = state.sweeps.remove(&tag);
        loop {
            let (next, counted) =
                sweep_page(ctx.control, store, inc, after.as_deref(), ctx.limits.sweep).await?;
            ledger |= counted;
            match next {
                None => {
                    state.settled.insert(tag.clone());
                    break;
                }
                Some(n) if began.elapsed() >= ctx.limits.wall => {
                    state.sweeps.insert(tag.clone(), n);
                    break;
                }
                Some(n) => after = Some(n),
            }
        }
    }
    if let Some(jobs) = state.loose.remove(&tag) {
        let mut kept = Vec::new();
        for job in jobs {
            store.release_job(&job).await?;
            // Still live and unnamed: its files wait for the retry, counted.
            if !store.job_uploads(&job, now_unix()).await?.is_empty() {
                kept.push(job);
            }
        }
        if !kept.is_empty() {
            state.loose.insert(tag.clone(), kept);
        }
    }
    ledger |= hand_over(ctx.control, store, inc).await?;
    Ok(Prepared {
        resolved,
        ledger,
        ready: !resolved.more && state.settled.contains(&tag),
    })
}

/// One bounded pass over `store`'s backup queue for `inc` (module docs), holding `gate`.
pub(crate) async fn send_project(
    ctx: FilesCtx<'_>,
    svc: &ObjectStoreService,
    store: &ObjectStore,
    inc: &Incarnation,
    key: &DataKey,
    gate: &ProjectWriteGuard,
    state: &mut FilesState,
) -> Result<SendReport> {
    let mut report = SendReport::default();
    let prepared = tokio::select! {
        biased;
        _ = gate.draining() => {
            report.interrupted = true;
            return Ok(report);
        }
        p = prepare(ctx, store, inc, key, state) => p?,
    };
    report.resolved = prepared.resolved;
    report.ledger = prepared.ledger;
    if !prepared.ready {
        report.cut = true;
        return Ok(report);
    }

    let began = Instant::now();
    let mut passed: HashSet<(String, String, u64)> = HashSet::new();
    let mut in_a_row = 0u64;
    let mut retries = Retries::due(store, now_unix(), ctx.limits.wall / 4).await?;
    'pass: loop {
        retries.move_on(store).await?;
        let jobs = store
            .next_backup_batch_except(BATCH + passed.len(), retries.held())
            .await?;
        let fresh: Vec<_> = jobs
            .into_iter()
            .filter(|j| !passed.contains(&(j.bucket.clone(), j.key.clone(), j.change)))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for mut job in fresh {
            if in_a_row >= MAX_FAILURES_IN_A_ROW {
                break 'pass;
            }
            // Retries in vain alone don't use the time up: one long read an hour could then keep
            // every other file from its turn. Past it no more of them are due.
            let only_vain = retries.vain > 0 && report.tried == retries.vain;
            if report.tried >= ctx.limits.versions
                || report.bytes >= ctx.limits.bytes
                || (began.elapsed() >= ctx.limits.wall && !only_vain)
            {
                report.cut = true;
                break 'pass;
            }
            let marked = job.unreadable_unix.is_some();
            if marked && !retries.more() {
                continue; // the next batch passes over it
            }
            report.tried += 1;
            passed.insert((job.bucket.clone(), job.key.clone(), job.change));
            let start = Instant::now();
            let files_before = report.files;
            let opened = tokio::select! {
                biased;
                _ = gate.draining() => None,
                o = unreadable(store, &mut job, ctx.sender.read_limit()) => Some(o),
            };
            let read_again = marked && matches!(opened, Some(Ok(None)));
            let gone = read_again && !store.note_unreadable(&job, None).await?;
            let mut held = None;
            let sent = match opened {
                None => None,
                Some(Err(e)) => Some(Err(e)),
                Some(Ok(Some(unread))) => Some(Ok(Sent::Unread(unread))),
                Some(Ok(None)) if gone => {
                    retries.readable();
                    Some(Ok(Sent::Gone)) // and stands at no limit
                }
                Some(Ok(None)) => {
                    if marked {
                        retries.readable();
                        if began.elapsed() >= ctx.limits.wall {
                            report.cut = true; // it goes in the next, in its old place
                            break 'pass;
                        }
                    }
                    if job.uploaded.len() < job.segments.len() {
                        let bytes = sealed_bytes(&job)?;
                        held = Held::take(ctx.control, inc.owner(), bytes, 1)?;
                        if held.is_none() {
                            report.refused = Some(bytes);
                            break 'pass;
                        }
                        svc.backup_booked(&inc.id);
                    }
                    tokio::select! {
                        biased;
                        // A delete is waiting: let go now. An upload cut off here stays
                        // journalled; the let-go below counts it and every file sent for the
                        // version.
                        _ = gate.draining() => None,
                        s = send_version(ctx.sender, store, key, job.clone(), &mut report) => {
                            Some(s)
                        }
                    }
                }
            };
            let sent = match sent {
                Some(Ok(Sent::Marked)) => {
                    report.ledger |= hand_over_sent(ctx.control, store, inc, held)
                        .await
                        .context("handing a named version to the ledger")?;
                    in_a_row = 0;
                    if !pay(ctx, gate).await {
                        report.interrupted = true;
                        break 'pass;
                    }
                    continue;
                }
                Some(Ok(Sent::Unread(u))) => Some(Ok(Some(u))),
                Some(Ok(Sent::Gone)) => Some(Ok(None)),
                Some(Err(e)) => Some(Err(e)),
                None => None,
            };
            match let_go(ctx.control, store, inc, &job).await {
                Ok(changed) => {
                    report.ledger |= changed;
                    drop(held);
                }
                Err(e) => {
                    if let Some(h) = held {
                        h.keep();
                    }
                    if sent.is_none() {
                        // Draining: the delete counts what this couldn't, before the root goes.
                        report.interrupted = true;
                        return Ok(report);
                    }
                    return Err(e.context("counting a let-go version's files"));
                }
            }
            let uploaded = report.files > files_before;
            let pays = match sent {
                None => {
                    report.interrupted = true;
                    break 'pass;
                }
                Some(Ok(u)) => match u {
                    Some(u) if u.note(store, &job, retries.now).await? => {
                        if marked {
                            retries.failed(start.elapsed());
                        }
                        u.report(&inc.id, &mut report);
                        if !job.uploaded.is_empty() || uploaded {
                            keep_loose(state, inc, job);
                        }
                        uploaded || !marked
                    }
                    // An overwrite or a delete replaced it: the tenant's change, no failure.
                    _ => {
                        report.stale += 1;
                        uploaded
                    }
                },
                Some(Err(e)) => {
                    in_a_row += 1;
                    report.failed += 1;
                    warn!(project = %inc.id, bucket = %job.bucket, error = %format!("{e:#}"),
                        "off-host files: a version failed to send; retried next pass");
                    keep_loose(state, inc, job);
                    true
                }
            };
            if pays && !pay(ctx, gate).await {
                report.interrupted = true;
                break 'pass;
            }
        }
    }
    Ok(report)
}

/// Wait until a version's commits are paid for (module docs, step 5). False, at once, if a delete
/// begins to drain the project first.
async fn pay(ctx: FilesCtx<'_>, gate: &ProjectWriteGuard) -> bool {
    tokio::select! {
        biased;
        _ = gate.draining() => false,
        () = ctx.sender.read_limit().take(ctx.file_charge) => true,
    }
}

/// `job` was let go of while live: its uploads, kept for the retry, go to the outbox once it no
/// longer is.
fn keep_loose(state: &mut FilesState, inc: &Incarnation, job: BackupJob) {
    let tag = inc.tag();
    let loose = state.loose.entry(tag.clone()).or_default();
    let same = |j: &BackupJob| (j.change, &j.bucket, &j.key) == (job.change, &job.bucket, &job.key);
    if loose.iter().any(same) {
        // From an earlier try: each more would bring the next sweep nearer.
    } else if loose.len() < MAX_LOOSE {
        loose.push(job);
    } else {
        state.settled.remove(&tag);
    }
}

#[cfg(test)]
#[path = "files_send_altered_tests.rs"]
mod altered_tests;
#[cfg(test)]
#[path = "files_send_charge_tests.rs"]
mod charge_tests;
#[cfg(test)]
#[path = "files_send_crash_tests.rs"]
mod crash_tests;
#[cfg(test)]
#[path = "files_send_tests.rs"]
pub(super) mod tests;
#[cfg(test)]
#[path = "files_send_unreadable_tests.rs"]
pub(super) mod unreadable_tests;
