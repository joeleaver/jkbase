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
//! 2. Uploads in doubt are looked up at the provider ([`files_resolve`]), a bounded batch per
//!    pass; those it gives no clear answer for wait, and hold up no other version, unless they are
//!    so many in a row that it looks to be down: then nothing new is sent. Before an
//!    incarnation's first send in this process all of them are gone through, then the engine's
//!    sent files swept, a bounded page at a time ([`files_ledger::sweep_page`]): what a crash
//!    left uncounted reaches the tail.
//!    Versions let go of while live are released once they no longer are. Then the outbox
//!    goes to the ledger ([`files_ledger`]).
//! 3. Versions oldest change first, small ones in groups that share their commits ([`send_group`]),
//!    each other alone ([`send_pass`]). Each books its sealed bytes against its owner's limit
//!    BEFORE the first byte; a refusal ends the pass, as skipping to younger versions would starve
//!    the oldest. Each segment gets a fresh random file id (`o/<ObjectId>`, never the segment id),
//!    journalled with its sealed size before its first byte, and is sealed unencoded (exact size up
//!    front, no compression side channel) and streamed from a pinned local read. A version whose
//!    bytes can't be read here ([`send_version`]) stops no other: it is marked in its row, keeps
//!    its place and is passed over, to be tried again an hour later at the earliest, a bounded
//!    number in vain a pass ([`Retries`]). It is read whole first ([`unreadable`]): only if that
//!    goes well does its mark end, and it is one like any other, a refusal included. Each pass
//!    marks what it finds, so one that ends among such files leaves fewer for the next, and every
//!    good one is reached: a pass whose time went on retries in vain still tries one version more.
//!    Any other failure is taken for the provider's, and three in a row end the pass, those the
//!    look-ups ended with included.
//! 4. The engine names the version only if it still may (`born <= change`, newer than the
//!    named one, not remote), in the commit that records its last segment as sent. Then the
//!    outbox goes to the ledger, then the named total, and with it the booking is given back.
//!    A version let go of unnamed (a delete's drain, an error, bytes unreadable or reclaimed by
//!    an overwrite) has its files counted first ([`files_ledger::let_go`], P0-LED-2); if that
//!    fails the booking is kept.
//! 5. The commits are paid for ([`FilesCtx::file_charge`]). A file of one segment sent alone costs
//!    four, six if it replaces one sent before (the old one's way to the tail), each flushed to
//!    disk, however small it is; a group costs as many together. The read limit alone counts next
//!    to nothing for a small file. So each version, or group, tried counts a fixed amount against
//!    that limit too, a group a little more for each file, and is waited for before the next: once
//!    it is settled, so no booking, pin or upload waits. One that turned out gone costs nothing,
//!    nor does a marked file read again in vain (those are few a pass). By the version, not the
//!    segment: each further segment costs two commits more, but all but the last hold 5 MiB at
//!    least, read three times under the same limit.
//!
//! **Who sends.** One sender, on the off-host job's own low-priority thread, one pass at a time,
//! beside the database and index copies ([`super::lanes`]); reservations are reset at its start
//! ([`FilesState`]). Whose pass is next is [`super::files_round`]'s to say.
//!
//! [`send_group`]: super::send_group
//! [`send_pass`]: super::send_pass
//! [`files_ledger`]: super::files_ledger
//! [`files_ledger::sweep_page`]: super::files_ledger::sweep_page
//! [`files_ledger::let_go`]: super::files_ledger::let_go
//! [`files_resolve`]: super::files_resolve
//! [`send_version`]: super::send_version
//! [`unreadable`]: super::send_version::unreadable
//! [`sealing_key`]: crate::slow_remote::keys::sealing_key

use super::copy_turns::Turns;
use super::files_ledger::{SWEEP, hand_over, sweep_page};
use super::files_resolve::{Doubts, LookUps, Resolved, resolve};
use super::now_unix;
use super::send_pass::Pass;
use super::send_version::Retries;
pub(crate) use super::send_version::sent_segment;
use crate::objectstore_service::ObjectStoreService;
use anyhow::{Context, Result};
use jkbase_backup::Sender;
use jkbase_common::backup::WaitingWhy;
use jkbase_control::project_gate::ProjectWriteGuard;
use jkbase_control::store::{LedgerOwner, Store};
use jkbase_objectstore::{BackupJob, MarkOutcome, ObjectStore};
use jkbase_seal::DataKey;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;
use tokio::time::Instant;

/// Versions read from the queue per index read.
const BATCH: usize = 64;
/// Versions failing in a row that end a pass: the provider is likely down.
pub(super) const MAX_FAILURES_IN_A_ROW: u64 = 3;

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
    /// What one pass may look up of uploads in doubt.
    pub(crate) look: LookUps,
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
            look: LookUps::default(),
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
    /// Bytes a version sent alone counts against the sender's read limit besides those read, for
    /// the disk writes its commits cost; of a group the first does, and each other an eighth
    /// ([`send_group`](super::send_group)).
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
    /// Count what became of a version all of whose files are off-host. False if its bytes aren't
    /// those stored, so that it is the caller's to mark.
    pub(super) fn marked(&mut self, outcome: MarkOutcome) -> bool {
        match outcome {
            MarkOutcome::Named => self.named += 1,
            MarkOutcome::NamedUnchecked => {
                self.named += 1;
                self.unchecked += 1;
            }
            MarkOutcome::AlreadyNamed => {}
            MarkOutcome::Stale => self.stale += 1,
            MarkOutcome::Altered => return false,
        }
        true
    }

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
            // Not one waiting out its hour (`awaited`): a restart alone leaves such, all being well.
            let failing = self.failed > 0 || self.resolved.unclear > 0;
            failing.then_some(WaitingWhy::SendingFailing)
        }
    }
}

/// The sender's memory across rounds.
#[derive(Default)]
pub(crate) struct FilesState {
    pub(super) started: bool,
    /// Incarnations ([`Incarnation::tag`]) swept this process.
    pub(super) settled: HashSet<String>,
    /// Uploads in doubt, by incarnation.
    pub(super) doubts: HashMap<String, Doubts>,
    /// Where an unfinished sweep resumes, by incarnation.
    sweeps: HashMap<String, String>,
    /// Versions let go of while live, by incarnation: their files stay for the retry, and go
    /// to the outbox once the version is neither live nor named.
    pub(super) loose: HashMap<String, Vec<BackupJob>>,
    /// Whose turn is next. Nothing is ever half done: its places stay empty.
    pub(super) turns: Turns<()>,
}

/// What a pass's first steps (module docs, step 2) found.
struct Prepared {
    resolved: Resolved,
    ledger: bool,
    /// Nothing a crash left is still to be found: versions may be sent.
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
    let tag = inc.tag();
    let mut resolved = Resolved::default();
    // A sweep under way began once the whole journal had been looked up.
    if !state.sweeps.contains_key(&tag) {
        let doubts = state.doubts.entry(tag.clone()).or_default();
        let from = (ctx.control, ctx.sender, ctx.limits.look);
        resolved = resolve(from, store, inc, key, doubts)
            .await
            .context("resolving pending uploads")?;
    }
    let mut ledger = resolved.ledger;
    // What this process left in doubt it counted then: only a crash's has to be found first.
    let known = state.settled.contains(&tag) || !resolved.more;
    if known && !state.settled.contains(&tag) {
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
        ready: state.settled.contains(&tag),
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

    // Rows past this pass's look-ups: the round goes on with them.
    report.cut = report.resolved.more && !report.resolved.down;
    let mut passed = store.pending_versions().await?;
    let retries = Retries::due(store, now_unix(), ctx.limits.wall / 4).await?;
    let in_a_row = if report.resolved.down {
        MAX_FAILURES_IN_A_ROW
    } else {
        // Uploads that failed lately and never arrived leave one try, to see if it takes any now.
        let lately = report.resolved.awaited.min(MAX_FAILURES_IN_A_ROW - 1);
        report.resolved.vain.max(lately)
    };
    let mut pass = Pass {
        ctx,
        svc,
        store,
        inc,
        key,
        gate,
        state,
        report,
        began: Instant::now(),
        in_a_row,
        retries,
    };
    loop {
        pass.retries.move_on(store).await?;
        let jobs = store
            .next_backup_batch_except(BATCH + passed.len(), pass.retries.held())
            .await?;
        let mut fresh: VecDeque<_> = jobs
            .into_iter()
            .filter(|j| !passed.contains(&version(j)))
            .collect();
        if fresh.is_empty() {
            return Ok(pass.report);
        }
        while !fresh.is_empty() {
            let Some(went) = pass.next(&mut fresh).await? else {
                return Ok(pass.report);
            };
            passed.extend(went);
        }
    }
}

/// What tells `job`'s version from every other.
pub(super) fn version(job: &BackupJob) -> (String, String, u64) {
    (job.bucket.clone(), job.key.clone(), job.change)
}

#[cfg(test)]
#[path = "files_send_altered_tests.rs"]
mod altered_tests;
#[cfg(test)]
#[path = "files_send_charge_tests.rs"]
pub(super) mod charge_tests;
#[cfg(test)]
#[path = "files_send_crash_tests.rs"]
pub(super) mod crash_tests;
#[cfg(test)]
#[path = "files_send_tests.rs"]
pub(super) mod tests;
#[cfg(test)]
#[path = "files_send_unreadable_tests.rs"]
pub(super) mod unreadable_tests;
