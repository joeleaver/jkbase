//! Index copies (docs/cold-storage-tier-design.md, "What is backed up" and "The life of a
//! copy"): what makes a project's sent files restorable. The files are already off-host
//! ([`super::files_send`]); a copy is the index naming them, the part lists naming the files,
//! and a record naming both.
//!
//! Per project, under its write gate (a delete's drain ends the copy at once, before its
//! record), as one [`CopyJob`] carried across rounds:
//!
//! 1. The engine writes a copy holding only what is off-host (`backup_snapshot`) into a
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
//! **Bounded per project.** A project's turn gets [`COPY_BUDGET`] a round: a copy that needs
//! longer stops at a safe point and carries on next round where it stopped, so one tenant's
//! million objects take several rounds, not every other tenant's turn. A failed copy backs
//! off ([`backoff`]), so one failing every time costs a turn every few hours, not every round.
//!
//! **Fair between projects.** Turns go round every project in id order, across rounds, copies
//! under way included: however many big ones there are, each due project gets its turn within
//! one time round, and each big one another [`COPY_BUDGET`]. At most [`MAX_PAUSED`] copies wait
//! half done (each keeps its staged index on disk and an unfinished list in memory). One more
//! project that needs longer than a turn queues, first come first served, for the next of those
//! places, taking no turns meanwhile; its finished nightly lists are kept, so little is redone.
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
//! ([`FILES_COPIES_PER_DAY`]), so no tenant's churn buys more copies. A round is bounded in
//! time and resumes at the project after the last it reached.
//!
//! **Hostile tenants.** The index's bytes are the tenant's: it is sealed, never opened here
//! beyond the engine's own reader of a copy it just wrote. Remote names are random
//! (`o/<ObjectId>`), never a segment or project id.

use super::copy_job::{CopyJob, LostParts};
use super::now_unix;
use super::part_lists::CONFIRMS;
use crate::objectstore_service::ObjectStoreService;
use crate::slow_remote::keys::{self, MoverKeys};
use anyhow::{Context, Result};
use jkbase_backup::part_list::MAX_ENTRIES;
use jkbase_backup::{ItemId, ItemKind, Sender};
use jkbase_control::store::{CopySchedule, Store};
use jkbase_objectstore::ObjectStore;
use jkbase_seal::DataKey;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// What a project's Files item is called in its catalogue.
pub(crate) const FILES_ITEM: &str = "objects";
/// A nightly copy is due this long after the last: a day, less a tick's slack so a copy
/// taken a little late doesn't push every later one back a round.
const NIGHTLY_EVERY_SECS: u64 = 24 * 60 * 60 - 30 * 60;
/// An hourly copy is due this long after the last copy of either kind.
const HOURLY_EVERY_SECS: u64 = 60 * 60 - 5 * 60;
/// Copies a day per Files item, and per tenant that many per live item: one nightly, about
/// 24 hourly, and slack.
pub(crate) const FILES_COPIES_PER_DAY: usize = 27;
/// Longest one round's copies take, all projects together.
const ROUND_WALL: Duration = Duration::from_secs(30 * 60);
/// Longest one project's copy works in one round before it stops at a safe point.
pub(crate) const COPY_BUDGET: Duration = Duration::from_secs(5 * 60);
/// Copies that may wait half done at once.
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
    /// One project's copy time per round: [`COPY_BUDGET`].
    pub(crate) budget: Duration,
    /// All projects' together: [`ROUND_WALL`].
    pub(crate) round_wall: Duration,
    /// [`MAX_PAUSED`] and [`CONFIRMS`], smaller in tests.
    pub(crate) max_paused: usize,
    pub(crate) confirms: usize,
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
        }
    }

    pub(crate) fn sender(&self, schedule: CopySchedule) -> Result<&'a Sender> {
        match schedule {
            CopySchedule::Nightly => Ok(self.nightly),
            CopySchedule::Hourly => self.hourly.context("no hourly bucket"),
        }
    }
}

/// What carries over between rounds: where the next starts, the copies under way, the projects
/// queued for a place among them, and those backing off after a failure.
#[derive(Default)]
pub(crate) struct CopyState {
    after: Option<String>,
    jobs: HashMap<String, (CopyJob, Instant)>,
    /// Projects whose copy outlasts a turn, waiting for a place in `jobs`, longest first.
    waiting: VecDeque<String>,
    failures: HashMap<String, (u32, Instant)>,
}

impl CopyState {
    /// Whether `pid`, with no copy under way, may keep one: a place is free once everyone
    /// queued before it has theirs.
    fn has_place(&self, pid: &str, max: usize) -> bool {
        let before = self.waiting.iter().position(|w| w == pid);
        self.jobs.len() + before.unwrap_or(self.waiting.len()) < max
    }

    /// Copies under way.
    #[cfg(test)]
    pub(crate) fn under_way(&self) -> usize {
        self.jobs.len()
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
    /// Copies stopped at a safe point, to carry on next round.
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
    /// Stopped at a safe point: the copy carries on next round.
    Paused,
    /// Out of time with no place to wait half done: starts again once it has one.
    Queued,
    Copied(CopySchedule),
}

/// One round over every project, copies under way and new ones alike, resuming after the last
/// one the previous round reached (module docs, "Fair between projects").
pub(crate) async fn copy_round(
    ctx: CopyCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut CopyState,
) -> Result<CopyRoundReport> {
    let mut ids: Vec<String> = ctx
        .control
        .list_projects()?
        .into_iter()
        .map(|p| p.id)
        .collect();
    ids.sort_unstable();
    state.jobs.retain(|pid, _| ids.binary_search(pid).is_ok());
    state
        .failures
        .retain(|pid, _| ids.binary_search(pid).is_ok());
    state.waiting.retain(|pid| ids.binary_search(pid).is_ok());
    let start = state
        .after
        .as_ref()
        .map_or(0, |a| ids.partition_point(|id| id <= a));
    let n = start.min(ids.len());
    ids.rotate_left(n);
    let began = Instant::now();
    let mut report = CopyRoundReport::default();
    let mut reached_all = true;
    let mut turns = 0u64;
    let mut refusal = None;
    for pid in ids {
        // At least one turn a round, so a round always moves on.
        if turns > 0 && began.elapsed() >= ctx.round_wall {
            reached_all = false;
            break;
        }
        let backing_off = state
            .failures
            .get(&pid)
            .is_some_and(|(_, until)| Instant::now() < *until);
        let queued = state.waiting.contains(&pid) && !state.has_place(&pid, ctx.max_paused);
        if backing_off || queued {
            state.after = Some(pid);
            continue;
        }
        turns += 1;
        let outcome = project_copy(ctx, keys, svc, &pid, state).await;
        // Whatever else came of its turn, it no longer needs the place kept for it.
        if !matches!(outcome, Ok(Outcome::Queued)) {
            state.waiting.retain(|w| *w != pid);
        }
        match outcome {
            Ok(o) => {
                if matches!(o, Outcome::Copied(_)) {
                    state.failures.remove(&pid);
                }
                match o {
                    Outcome::Copied(CopySchedule::Nightly) => report.nightly += 1,
                    Outcome::Copied(CopySchedule::Hourly) => report.hourly += 1,
                    Outcome::KeyPending => report.keys_pending = true,
                    Outcome::Paused => report.paused += 1,
                    Outcome::Queued => report.queued += 1,
                    Outcome::Skipped => {}
                }
            }
            Err(e) => {
                report.failed += 1;
                let n = state.failures.get(&pid).map_or(0, |(n, _)| *n) + 1;
                let wait = backoff(n);
                state
                    .failures
                    .insert(pid.clone(), (n, Instant::now() + wait));
                if let Some(LostParts(lost)) = e.downcast_ref::<LostParts>() {
                    report.lost_parts += lost;
                }
                let refused = |c: &(dyn std::error::Error + 'static)| {
                    let e = c.downcast_ref::<jkbase_backup::Error>()?;
                    matches!(e, jkbase_backup::Error::Denied { .. }).then(|| e.to_string())
                };
                if let Some(r) = e.chain().find_map(refused) {
                    report.denied += 1;
                    refusal = Some(r);
                }
                warn!(project = %pid, failures = n, retry_in_secs = wait.as_secs(),
                    error = %format!("{e:#}"), "off-host index copy failed");
            }
        }
        state.after = Some(pid);
    }
    if reached_all {
        state.after = None;
    }
    // Once a round: a policy that lacks a permission fails every project's copy alike.
    if let Some(refusal) = refusal {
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
    Ok(report)
}

/// `pid`'s copy under its write gate: the one under way, else a new one if due.
pub(crate) async fn project_copy(
    ctx: CopyCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    pid: &str,
    state: &mut CopyState,
) -> Result<Outcome> {
    let Some(gate) = svc.gates().try_enter(pid) else {
        return Ok(Outcome::Skipped);
    };
    // Under the gate: the generation as of now, before any data is taken (P0-KEY-2). A copy
    // under way of an earlier incarnation, or too old, is dropped.
    let generation = ctx.control.project_generation(pid)?;
    let held = state.jobs.remove(pid).filter(|(job, at)| {
        Some(&job.generation) == generation.as_ref() && at.elapsed() < max_age(job.schedule)
    });
    // A copy under way keeps its place; any other needs one free if it is to wait half done.
    let may_pause = held.is_some() || state.has_place(pid, ctx.max_paused);
    let Some(generation) = generation else {
        return Ok(Outcome::Skipped);
    };
    let Some(store) = svc.pass_store(pid).await? else {
        return Ok(Outcome::Skipped);
    };
    let deadline = Instant::now() + ctx.budget;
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
                let job = CopyJob::start(ctx, &store, item, &generation, &key, schedule).await?;
                (job, Instant::now())
            }
        };
        run(ctx, &store, &key, job, deadline, &gate).await.map(Some)
    }
    .await;
    svc.close_store(store).await;
    if let Ok(Some((Some(_), _))) = &out
        && !may_pause
    {
        if !state.waiting.iter().any(|w| w == pid) {
            state.waiting.push_back(pid.to_string());
        }
        return Ok(Outcome::Queued);
    }
    match out? {
        None => Ok(Outcome::KeyPending),
        Some((job, outcome)) => {
            if let Some(job) = job {
                state.jobs.insert(pid.to_string(), job);
            }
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
        .latest_backup_copy(item, Some(CopySchedule::Nightly))?;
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
    let latest = ctx.control.latest_backup_copy(item, None)?;
    Ok(older(latest, HOURLY_EVERY_SECS).then_some(CopySchedule::Hourly))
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
    let mut job = CopyJob::start(ctx, store, *item, generation, key, schedule).await?;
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
#[path = "files_copy_round_tests.rs"]
mod round_tests;
#[cfg(test)]
#[path = "files_copy_tests.rs"]
mod tests;
