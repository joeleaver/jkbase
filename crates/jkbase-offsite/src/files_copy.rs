//! Index copies (docs/cold-storage-tier-design.md, "What is backed up" and "The life of a
//! copy"): what makes a project's sent files restorable. The files are already off-host
//! ([`super::files_send`]); a copy is the index naming them, the part lists naming the files,
//! and a record naming both.
//!
//! Per project, under its write gate (a delete's drain ends the copy at once, before its
//! record), as one [`CopyJob`] carried across rounds:
//!
//! 1. The live index is read into the page cache if it fits, under the job's read limit, which is
//!    waited for here and not under the snapshot's transaction ([`super::warm`]). Then the engine
//!    writes a copy holding only what is off-host (`backup_snapshot`) into a
//!    private staging file in the work dir, removed however the copy ends.
//! 2. Its parts get lists ([`super::part_lists`]), each part listed checked at the provider
//!    first, by listing. Nightly lists are recorded in the engine once sent; hourly ones are
//!    the copy's own. A part the provider lost is unnamed and sent again, and the copy fails.
//! 3. The index goes as the record's `Main`, sealed with the project's confirmed data key.
//! 4. Listing check: the provider must hold the index and every list at their exact versions
//!    and sizes. The index is sent once more if missing; a missing nightly list is forgotten,
//!    so the next copy lists its parts again. Anything still missing ends the copy with no
//!    record and no catalogue row.
//! 5. The record ([`jkbase_backup::CopyRecord::new_files`]), sealed to the keeper and
//!    recovery keys, then its catalogue row, then the engine learns what is copied
//!    (`record_backup_copied`).
//!
//! The control store goes last, after the round ([`super::worker`]). A crash anywhere leaves
//! nothing named that isn't off-host: a list is recorded only after its upload, a record is
//! written only after the check, and a row only after its record.
//!
//! **Bounded per turn, fair between owners** ([`super::copy_turns`], with the worst delays).
//! Turns go round the owners, not the projects, half-done copies included: an owner's turn
//! gets [`COPY_BUDGET`], spent on as many of its projects as fit, and a round goes round until
//! no owner has work left or [`ROUND_WALL`] is up. So no tenant's million objects, or thousand
//! projects, cost another more than one turn a time round. A copy that needs longer stops at a
//! safe point and carries on at a later turn, every other one of its owner's starting with it.
//! At most [`MAX_PAUSED`] copies wait half done, one
//! an owner (each keeps its staged index on disk and an unfinished list in memory); an owner
//! with one more that needs longer than a turn queues, first come first served, for the next
//! of those places, that project taking no turns meanwhile. A copy too old ([`overdue`]) is
//! dropped before the next turn, whoever's that is, and its project queues again; a nightly one
//! is counted in the catalogue, to be told of with the late ones ([`super::late_copies`]). Only the
//! nightly lists it recorded are kept: the next copy names them, but its snapshot, sort, walk
//! (every part is checked again), index upload and end check are all done anew.
//!
//! **Backoff.** A failed copy backs off ([`backoff`]), so one failing every time costs a turn
//! every few hours, not every round. One that failed because parts were lost, and queued them
//! to be sent again, got somewhere: it waits only the first step, however often it happens, so
//! a project that lost far more than a copy may ask for ([`CONFIRMS`]) is repaired a round at
//! a time.
//!
//! **Which bucket.** Nightly copies go to the nightly bucket, kept and checked by the keeper.
//! Hourly copies, only with an `[hourly]` section, put their record, index and own lists in the
//! hourly bucket (Standard, 2-day lock). Parts, and the nightly part lists, always live in the
//! nightly bucket: an hourly copy names them there, and lives a fraction of the 30 days they
//! are locked for.
//!
//! **When.** A nightly copy once about every day, whatever changed; an hourly one about every
//! hour, only if the engine's copy sequence moved since the last copy of either kind (a named
//! version, a write, a delete). Both are bounded per item and per tenant
//! ([`FILES_COPIES_PER_DAY`]), so no tenant's churn buys more copies. A copy dated in the future
//! (the clock was ahead, then set right) puts off neither: the next is taken now, and counts.
//! **A project's first copy waits for its files**: until a round of sending files that began after
//! the project was noted, and got to them, has ended, an hour at most ([`FIRST_WAITS_SECS`]). Files
//! are sent beside the copies ([`super::lanes`]), and a copy made before them names nothing for a
//! day. A round is bounded in time and resumes at the owner after the last it served, so one may
//! end before a project's turn; another project's wait is no reason for this one's.
//!
//! **Hostile tenants.** The index's bytes are the tenant's: it is sealed, never opened here
//! beyond the engine's own reader of a copy it just wrote. Remote names are random
//! (`o/<ObjectId>`), never a segment or project id.

use super::copy_job::{CopyJob, LostParts};
use super::copy_turns::{Owner, Turns};
use super::now_unix;
use super::part_lists::CONFIRMS;
use super::warm::warm_index;
use anyhow::{Context, Result};
use jkbase_backup::part_list::MAX_ENTRIES;
use jkbase_backup::{ItemId, ItemKind, Sender};
use jkbase_control::store::{CopySchedule, Store};
use jkbase_objectstore::ObjectStore;
use jkbase_seal::DataKey;
use jkbase_storage::objectstore_service::ObjectStoreService;
use jkbase_storage::slow_remote::keys::{self, MoverKeys};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{error, info, warn};

/// What a project's Files item is called in its catalogue.
pub(crate) const FILES_ITEM: &str = "objects";
/// A nightly copy is due this long after the last: a day, less a tick's slack so a copy
/// taken a little late doesn't push every later one back a round.
pub(super) const NIGHTLY_EVERY_SECS: u64 = 24 * 60 * 60 - 30 * 60;
/// An hourly copy is due this long after the last copy of either kind.
const HOURLY_EVERY_SECS: u64 = 60 * 60 - 5 * 60;
/// Longest a first copy waits for the project's files to have had their turn.
pub(crate) const FIRST_WAITS_SECS: u64 = 60 * 60;
/// Copies a day per Files item, and per tenant that many per live item: one nightly, about
/// 24 hourly, and slack.
pub(crate) const FILES_COPIES_PER_DAY: usize = 27;
/// Longest one round's copies take, all projects together.
const ROUND_WALL: Duration = Duration::from_secs(30 * 60);
/// Longest one owner's copies work in one turn before they stop at a safe point.
pub(crate) const COPY_BUDGET: Duration = Duration::from_secs(5 * 60);
/// Copies that may wait half done at once, of different owners.
pub(crate) const MAX_PAUSED: usize = 4;
/// Parts checked per listing page of a copy's walk.
const PAGE: usize = 1000;

/// A copy still unfinished this long after its snapshot is dropped, and its place freed: what it
/// names would be too far behind the project. Room for many turns, yet well inside the lock on
/// the lists it already sent (30 days nightly, 2 hourly), which nothing names until it ends.
fn max_age(schedule: CopySchedule) -> Duration {
    Duration::from_secs(match schedule {
        CopySchedule::Nightly => 24 * 60 * 60,
        CopySchedule::Hourly => 6 * 60 * 60,
    })
}

/// Whether a copy under way, snapshotted at `at`, is past its [`max_age`].
fn overdue((job, at): &(CopyJob, Instant)) -> bool {
    at.elapsed() >= max_age(job.schedule)
}

/// What a copy round needs.
#[derive(Clone, Copy)]
pub(crate) struct CopyCtx<'a> {
    pub(crate) control: &'a Store,
    /// The nightly bucket's: nightly copies, and every part.
    pub(crate) nightly: &'a Sender,
    /// The `[hourly]` bucket's, if configured; none, no hourly copies.
    pub(crate) hourly: Option<&'a Sender>,
    pub(crate) work_dir: &'a Path,
    /// Entries per part list: [`MAX_ENTRIES`], smaller in tests.
    pub(crate) list_entries: usize,
    /// Parts per page of the walk, smaller in tests.
    pub(crate) page: usize,
    /// One owner's copy time per turn: [`COPY_BUDGET`].
    pub(crate) budget: Duration,
    /// All owners' together per round: [`ROUND_WALL`].
    pub(crate) round_wall: Duration,
    /// [`MAX_PAUSED`] and [`CONFIRMS`], smaller in tests.
    pub(crate) max_paused: usize,
    pub(crate) confirms: usize,
    /// When the last ended round that sent a project's files began, by project: a first copy waits
    /// for one begun after its item was made. `None` if there is none to wait for.
    pub(crate) files_through: Option<&'a HashMap<String, u64>>,
}

impl<'a> CopyCtx<'a> {
    pub(crate) fn new(
        control: &'a Store,
        nightly: &'a Sender,
        hourly: Option<&'a Sender>,
        work_dir: &'a Path,
    ) -> Self {
        Self {
            control,
            nightly,
            hourly,
            work_dir,
            list_entries: MAX_ENTRIES,
            page: PAGE,
            budget: COPY_BUDGET,
            round_wall: ROUND_WALL,
            max_paused: MAX_PAUSED,
            confirms: CONFIRMS,
            files_through: None,
        }
    }

    pub(crate) fn sender(&self, schedule: CopySchedule) -> Result<&'a Sender> {
        match schedule {
            CopySchedule::Nightly => Ok(self.nightly),
            CopySchedule::Hourly => self.hourly.context("no hourly bucket"),
        }
    }
}

/// What carries over between rounds: whose turn is next, the copies half done and the queue
/// for a place among them, and the projects backing off after a failure.
#[derive(Default)]
pub(crate) struct CopyState {
    turns: Turns<(CopyJob, Instant)>,
    failures: HashMap<String, (u32, Instant)>,
}

impl CopyState {
    /// Copies under way.
    #[cfg(test)]
    pub(crate) fn under_way(&self) -> usize {
        self.turns.half_done()
    }

    /// Count `pid`'s failure `e`, and say how long it waits: longer each time in a row, but
    /// from the start again if it got somewhere (module docs, "Backoff").
    fn failed(&mut self, pid: &str, e: &anyhow::Error) -> Duration {
        let progress = e
            .downcast_ref::<LostParts>()
            .is_some_and(|l| l.requeued > 0);
        let before = self.failures.get(pid).map_or(0, |(n, _)| *n);
        let n = if progress { 1 } else { before + 1 };
        let wait = backoff(n);
        self.failures
            .insert(pid.to_string(), (n, Instant::now() + wait));
        wait
    }
}

/// How long a project waits after its `n`th failure in a row: about a round, doubling, at
/// most six hours.
pub(crate) fn backoff(n: u32) -> Duration {
    let base = Duration::from_secs(10 * 60);
    base.saturating_mul(1 << n.saturating_sub(1).min(6))
        .min(Duration::from_secs(6 * 60 * 60))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyRoundReport {
    pub(crate) nightly: u64,
    pub(crate) hourly: u64,
    pub(crate) failed: u64,
    /// Turns a copy ended at a safe point, to carry on in a later one.
    pub(crate) paused: u64,
    /// Copies that need longer than a turn and queued for a place.
    pub(crate) queued: u64,
    /// Copies failed because the provider refused the call: the key's policy, nothing lost.
    pub(crate) denied: u64,
    /// Parts found missing at the provider, unnamed to send again.
    pub(crate) lost_parts: u64,
    /// A project's data key is pending: the round's control-store copy must confirm it.
    pub(crate) keys_pending: bool,
}

/// How one project's turn went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Gone, deleting, not due, over its allowance, backing off, or cut by a delete.
    Skipped,
    KeyPending,
    /// Stopped at a safe point: the copy carries on at a later turn.
    Paused,
    /// Out of time with no place to wait half done, or with less than a whole turn: dropped.
    NoPlace,
    Copied(CopySchedule),
}

/// One round of turns, copies under way and new ones alike, going on after the owner the
/// previous round served last (module docs, "Bounded per turn, fair between owners").
pub(crate) async fn copy_round(
    ctx: CopyCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut CopyState,
) -> Result<CopyRoundReport> {
    let projects = ctx.control.projects_read()?.read;
    let live: HashSet<&str> = projects.iter().map(|p| p.id.as_str()).collect();
    state.failures.retain(|pid, _| live.contains(pid.as_str()));
    let mut ring = state.turns.begin(&projects);
    let began = Instant::now();
    let mut tally = Tally::default();
    let mut turns = 0u64;
    loop {
        // Before every turn, not in the late copy's own: its owner may have many projects to get
        // round first. A place that came free, so or otherwise, is used this round.
        for (_, pid, (job, _)) in state.turns.drop_overdue(overdue) {
            warn!(project = %pid, files = job.files(),
                "off-host index copy dropped: not finished in time; it starts again");
            if job.schedule == CopySchedule::Nightly
                && let Err(e) = ctx.control.note_copy_out_of_time(&job.item, job.files())
            {
                warn!(project = %pid, error = %format!("{e:#}"),
                    "off-host index copies: couldn't note one that didn't finish in time");
            }
        }
        state.turns.rejoin(&mut ring, ctx.max_paused);
        let Some((owner, mut todo)) = ring.pop_front() else {
            break;
        };
        // At least one turn a round, so a round always moves on.
        if turns > 0 && began.elapsed() >= ctx.round_wall {
            ring.push_front((owner, todo));
            break;
        }
        if !state.turns.visit(&owner) {
            ring.push_back((owner, todo));
            continue;
        }
        let start = Instant::now();
        let deadline = start + ctx.budget;
        let big = state.turns.start(&owner, &mut todo, ctx.max_paused);
        let mut worked = false;
        while let Some(pid) = todo.pop_front() {
            let in_order = big.as_ref() != Some(&pid);
            let backing_off = state
                .failures
                .get(&pid)
                .is_some_and(|(_, until)| Instant::now() < *until);
            if backing_off {
                state.turns.ended(&owner, &pid); // no place is kept free for it meanwhile
            }
            if backing_off || state.turns.waits(&owner, &pid, ctx.max_paused) {
                if in_order {
                    state.turns.reach(&owner, &pid);
                }
                continue;
            }
            let whole = !worked;
            worked = true;
            let turn = Turn {
                owner: &owner,
                deadline,
                whole,
            };
            let outcome = project_copy(ctx, keys, svc, turn, &pid, state).await;
            let unfinished = matches!(outcome, Ok(Outcome::Paused | Outcome::NoPlace));
            if unfinished && !whole {
                // Cut off by its owner's other projects, not by its own size: first next turn.
                todo.push_front(pid);
                break;
            }
            if in_order {
                state.turns.reach(&owner, &pid);
            }
            match outcome {
                Ok(Outcome::NoPlace) => {
                    tally.report.queued += 1;
                    state.turns.want_place(&owner, &pid);
                }
                // Whatever else came of its turn, it needs no place, or has one.
                _ => state.turns.ended(&owner, &pid),
            }
            tally.count(&pid, outcome, state);
            if unfinished {
                todo.push_back(pid);
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        if worked {
            turns += 1;
            state.turns.charge(&owner, start.elapsed(), ctx.budget);
        }
        if !todo.is_empty() {
            ring.push_back((owner, todo));
        }
    }
    if ring.is_empty() {
        state.turns.idle();
    }
    Ok(tally.finish())
}

/// A round's report in the making, and one refusal to log at its end.
#[derive(Default)]
struct Tally {
    report: CopyRoundReport,
    refusal: Option<String>,
}

impl Tally {
    /// Count how `pid`'s turn went; a failure backs it off, a copy clears its failures.
    fn count(&mut self, pid: &str, outcome: Result<Outcome>, state: &mut CopyState) {
        let report = &mut self.report;
        let e = match outcome {
            Ok(o) => {
                match o {
                    Outcome::Copied(schedule) => {
                        state.failures.remove(pid);
                        match schedule {
                            CopySchedule::Nightly => report.nightly += 1,
                            CopySchedule::Hourly => report.hourly += 1,
                        }
                    }
                    Outcome::KeyPending => report.keys_pending = true,
                    Outcome::Paused => report.paused += 1,
                    Outcome::NoPlace | Outcome::Skipped => {}
                }
                return;
            }
            Err(e) => e,
        };
        report.failed += 1;
        let wait = state.failed(pid, &e);
        if let Some(l) = e.downcast_ref::<LostParts>() {
            report.lost_parts += l.found;
        }
        let refused = |c: &(dyn std::error::Error + 'static)| {
            let e = c.downcast_ref::<jkbase_backup::Error>()?;
            matches!(e, jkbase_backup::Error::Denied { .. }).then(|| e.to_string())
        };
        if let Some(r) = e.chain().find_map(refused) {
            report.denied += 1;
            self.refusal = Some(r);
        }
        warn!(project = %pid, retry_in_secs = wait.as_secs(),
            error = %format!("{e:#}"), "off-host index copy failed");
    }

    /// Log once a round what no single copy should: a policy that lacks a permission fails
    /// every project's copy alike.
    fn finish(self) -> CopyRoundReport {
        let report = self.report;
        if let Some(refusal) = self.refusal {
            error!(
                copies = report.denied,
                "off-host index copies failed: {refusal}"
            );
        }
        if report.lost_parts > 0 {
            error!(
                lost = report.lost_parts,
                "off-host index copies found parts missing at the provider this round"
            );
        }
        report
    }
}

/// The turn a project's copy runs in.
#[derive(Clone, Copy)]
pub(crate) struct Turn<'a> {
    pub(crate) owner: &'a Owner,
    pub(crate) deadline: Instant,
    /// Nothing else has used any of it: only a copy that outlasts a whole turn takes a place,
    /// so no owner's small ones hold one.
    pub(crate) whole: bool,
}

/// `pid`'s copy under its write gate, until the turn's end: the one under way, else a new one
/// if due. The turn's owner is `pid`'s as the round read it: a project deleted and registered to another
/// since fails the generation check, and the next round drops its place.
pub(crate) async fn project_copy(
    ctx: CopyCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    turn: Turn<'_>,
    pid: &str,
    state: &mut CopyState,
) -> Result<Outcome> {
    let Turn {
        owner,
        deadline,
        whole,
    } = turn;
    let Some(gate) = svc.gates().try_enter(pid) else {
        return Ok(Outcome::Skipped);
    };
    // Under the gate: the generation as of now, before any data is taken (P0-KEY-2). A copy
    // under way of an earlier incarnation is dropped; one too old was, before this turn.
    let generation = ctx.control.project_generation(pid)?;
    let held = state
        .turns
        .take(owner, pid)
        .filter(|(job, _)| Some(&job.generation) == generation.as_ref());
    // A copy under way keeps its place; any other needs one free if it is to wait half done.
    let may_pause = held.is_some() || (whole && state.turns.has_place(owner, pid, ctx.max_paused));
    let Some(generation) = generation else {
        return Ok(Outcome::Skipped);
    };
    let Some(store) = svc.pass_store(pid).await? else {
        return Ok(Outcome::Skipped);
    };
    let out = async {
        let Some(key) = keys::sealing_key(ctx.control, pid, &generation, keys)? else {
            return Ok(None);
        };
        let job = match held {
            Some(held) => held,
            None => {
                let item = ctx
                    .control
                    .backup_item(pid, &generation, ItemKind::Files, FILES_ITEM)?;
                let Some(schedule) = due(ctx, &store, &item).await? else {
                    return Ok(Some((None, Outcome::Skipped)));
                };
                if !ctx
                    .control
                    .may_send_backup_copy(&item, FILES_COPIES_PER_DAY)?
                {
                    info!(project = %pid, "off-host index copy skipped: today's copies already sent");
                    return Ok(Some((None, Outcome::Skipped)));
                }
                // Without a place to wait in, no longer than the turn: the snapshot would be dropped
                // as soon as it was made. With one, to its end: begun again it would only take
                // as long.
                let until = (!may_pause).then_some(deadline);
                let limit = ctx.sender(schedule)?.read_limit();
                let warmed = tokio::select! {
                    biased;
                    // Unlike the snapshot, this can be cut short for a delete.
                    _ = gate.draining() => return Ok(Some((None, Outcome::Skipped))),
                    w = warm_index(&store, pid, limit, until) => w,
                };
                if !may_pause && Instant::now() >= deadline {
                    return Ok(Some((None, Outcome::NoPlace)));
                }
                let job = CopyJob::start(ctx, &store, item, &generation, schedule, warmed).await?;
                let started = (job, Instant::now());
                if started.1 >= deadline {
                    return Ok(Some((Some(started), Outcome::Paused)));
                }
                started
            }
        };
        run(ctx, &store, &key, job, deadline, &gate).await.map(Some)
    }
    .await;
    svc.close_store(store).await;
    match out? {
        None => Ok(Outcome::KeyPending),
        Some((None, outcome)) => Ok(outcome),
        Some((Some(_), _)) if !may_pause => Ok(Outcome::NoPlace),
        Some((Some(job), outcome)) => {
            state.turns.keep(owner, pid, job);
            Ok(outcome)
        }
    }
}

/// Carry `job` on until `deadline`, or until a delete drains the project (the job is dropped
/// then: nothing of it named). Returns the job back if it paused.
async fn run(
    ctx: CopyCtx<'_>,
    store: &ObjectStore,
    key: &DataKey,
    (mut job, at): (CopyJob, Instant),
    deadline: Instant,
    gate: &jkbase_control::project_gate::ProjectWriteGuard,
) -> Result<(Option<(CopyJob, Instant)>, Outcome)> {
    let schedule = job.schedule;
    let done = tokio::select! {
        biased;
        // Dropped at an await: never between a record and its row, which has none.
        _ = gate.draining() => return Ok((None, Outcome::Skipped)),
        r = job.resume(ctx, store, key, deadline) => r?,
    };
    Ok(if done {
        (None, Outcome::Copied(schedule))
    } else {
        (Some((job, at)), Outcome::Paused)
    })
}

/// Which copy of `item` is due now, if any (module docs, "When").
async fn due(ctx: CopyCtx<'_>, store: &ObjectStore, item: &ItemId) -> Result<Option<CopySchedule>> {
    let now = now_unix();
    let older = |c: Option<jkbase_control::store::BackupCopy>, secs: u64| {
        c.is_none_or(|c| now.saturating_sub(c.taken_unix) >= secs)
    };
    let nightly = ctx
        .control
        .latest_backup_copy(item, Some(CopySchedule::Nightly), now)?;
    if nightly.is_none() && first_waits(ctx, item, now)? {
        return Ok(None);
    }
    // One found bad, or gone, is none: the next is due at once.
    let nightly = nightly.filter(|c| c.unfit_since().is_none());
    if older(nightly, NIGHTLY_EVERY_SECS) {
        return Ok(Some(CopySchedule::Nightly));
    }
    if ctx.hourly.is_none() {
        return Ok(None);
    }
    let (seq, copied) = store.backup_copy_seq().await?;
    if copied == Some(seq) {
        return Ok(None);
    }
    let latest = ctx.control.latest_backup_copy(item, None, now)?;
    Ok(older(latest, HOURLY_EVERY_SECS).then_some(CopySchedule::Hourly))
}

/// Whether `item`'s first copy still waits for its files to be sent (module docs, "When"). One
/// made in the future, by a clock since set right, waits for nothing.
fn first_waits(ctx: CopyCtx<'_>, item: &ItemId, now: u64) -> Result<bool> {
    let (Some(through), Some(row)) = (ctx.files_through, ctx.control.get_backup_item(item)?) else {
        return Ok(false);
    };
    let made = row.created_unix;
    let served = through.get(&row.project_id).is_some_and(|t| *t > made);
    Ok(!served
        && now
            .checked_sub(made)
            .is_some_and(|age| age < FIRST_WAITS_SECS))
}

/// One whole copy of `store` for `item`, however many steps it takes (module docs, steps
/// 1-5): what a round does over several turns, at once. Returns how many parts it checked.
#[cfg(test)]
pub(crate) async fn copy(
    ctx: CopyCtx<'_>,
    store: &ObjectStore,
    item: &ItemId,
    generation: &str,
    key: &DataKey,
    schedule: CopySchedule,
) -> Result<u64> {
    let mut job = CopyJob::start(ctx, store, *item, generation, schedule, None).await?;
    while !job
        .resume(ctx, store, key, Instant::now() + ctx.budget)
        .await?
    {}
    Ok(job.checked())
}

#[cfg(test)]
#[path = "files_copy_check_tests.rs"]
mod check_tests;
#[cfg(test)]
#[path = "files_copy_fair_tests.rs"]
mod fair_tests;
#[cfg(test)]
#[path = "files_copy_limit_tests.rs"]
mod limit_tests;
#[cfg(test)]
#[path = "files_copy_place_tests.rs"]
mod place_tests;
#[cfg(test)]
#[path = "files_copy_round_tests.rs"]
mod round_tests;
#[cfg(test)]
#[path = "files_copy_tests.rs"]
pub(crate) mod tests;
