//! Whose files go next: rounds of turns over the owners, each turn passes of
//! [`super::files_send`] over that owner's projects.
//!
//! **Shared by owner first**, then among that owner's projects, with the index copies' turns
//! ([`super::copy_turns`]; not their places, as a pass keeps all it did and nothing waits half
//! done). An owner's turn is one [`SendLimits`], spent on passes over as many of its projects as
//! fit, from the one after the last it reached. A pass cut short because the others had used
//! some of it goes first in the next turn, with all of it; one that used a whole turn up goes
//! after its owner's others; one that got no further at all (a stalled provider: one upload can
//! fail for longer than a turn) waits for the next round, or trying again would make up most
//! of this one. If it had only what others left, it starts that round's turn with all of it
//! ([`Turns::owe_whole`]): its oldest file may be all that fails, and the rest fit only in a
//! whole turn. A round goes round the owners until no pass left more to do or
//! [`SendLimits::round`] is up, and the next goes on after the owner served last. So no
//! tenant's churn, or thousand projects, cost another more than one turn a time round.
//!
//! **An overrun is paid for** ([`Turns::charge`]) in turns the others take meanwhile: an owner
//! with files left stays in the round, so the debt can't run down against nobody. It is
//! forgiven only when nobody was kept waiting. An owner whose key is pending or whose limit is
//! reached isn't: a turn sends it nothing. One whose uploads fail is, whether that cut its pass
//! or ended it early: the round forgives nothing, as files a turn is due are left. An unreadable
//! file is due none.
//!
//! **Worst delays.** `B` is a turn's time, `L` how far one runs past it, `W` a round's, `P` the
//! time from one round to the next, `A` the owners with files to send (or so many projects that
//! looking through them takes a turn):
//!
//! - an owner's next turn starts within `R = ceil(A * (B + L) / W) * P`, and `1 + floor(L / B)`
//!   times that if its last ran over: such a turn is charged ([`Turns::charge`]);
//! - a project's next pass starts within `R * (1 + 2 * own)`, `own` being the turns' worth its
//!   owner's other projects have to send, one each at most: twice, as each may be cut short
//!   once before its whole turn. If its own is cut short, a whole turn is the owner's next.
//!
//! No other owner's number of projects appears. `A` does, and nothing caps it, as for copies. `L`
//! is one version's upload, which only its owner's storage quota limits, after one read as long, if
//! a marked file's ended in vain past the time: one version more is tried then. A group of small
//! ones is no longer: past the time it begins no other upload. Or it is a pass's first steps: up to
//! `B` more of sweeping, or a minute of looking uploads up and one such check more
//! ([`files_resolve`]), as long as that file's own size allows. Each holds one version's or group's
//! charge besides ([`FilesCtx::file_charge`]): with three lanes reading, 7 s at the defaults, 15
//! minutes at the highest charge and the lowest read limit.
//!
//! [`FilesCtx::file_charge`]: super::files_send::FilesCtx::file_charge
//! [`files_resolve`]: super::files_resolve
//! [`SendLimits`]: super::files_send::SendLimits
//! [`SendLimits::round`]: super::files_send::SendLimits::round
//! [`Turns::charge`]: super::copy_turns::Turns::charge
//! [`Turns::owe_whole`]: super::copy_turns::Turns::owe_whole

use super::files_ledger::Incarnation;
use super::files_send::{FilesCtx, FilesState, SendReport, send_project};
use anyhow::Result;
use jkbase_common::backup::WaitingWhy;
use jkbase_storage::objectstore_service::ObjectStoreService;
use jkbase_storage::slow_remote::keys::{self, MoverKeys};
use std::collections::HashSet;
use tokio::time::Instant;
use tracing::{info, warn};

/// What a round did, and why it left a project for later.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RoundReport {
    pub(crate) passes: u64,
    /// A project's data key is pending: the round's control-store copy must confirm it.
    pub(crate) keys_pending: bool,
    /// A pass moved the ledger: the control-store copy should carry it promptly.
    pub(crate) ledger_changed: bool,
    /// Projects whose files had their turn, however it went. Not one whose key is pending, that
    /// the round's end came before, or that only had what its owner's others left of a turn.
    pub(crate) served: HashSet<String>,
}

/// One round of turns, going on after the owner the previous round served last, until no pass
/// left more to do (module docs).
pub(crate) async fn files_round(
    ctx: FilesCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut FilesState,
) -> Result<RoundReport> {
    if !state.started {
        // Nothing is in flight before the (only) sender's first pass.
        ctx.control.reset_backup_reservations()?;
        state.started = true;
    }
    // Whose a project is, as of now: one deleted and registered to another since is sent on this
    // owner's turn, but booked, under its gate, against the new one's limit.
    let mut ring = state.turns.begin(&ctx.control.projects_read()?.read);
    let began = Instant::now();
    let mut report = RoundReport::default();
    let mut turns = 0u64;
    // Projects whose last pass had uploads fail.
    let mut failing = HashSet::new();
    while let Some((owner, mut todo)) = ring.pop_front() {
        // At least one turn a round, so a round always moves on.
        if turns > 0 && began.elapsed() >= ctx.limits.round {
            return Ok(report);
        }
        if !state.turns.visit(&owner) {
            ring.push_back((owner, todo));
            continue;
        }
        turns += 1;
        let start = Instant::now();
        let mut limits = ctx.limits;
        let mut whole = true;
        while let Some(pid) = todo.pop_front() {
            let mut pass = SendReport::default();
            let mut pending = false;
            match project_pass(FilesCtx { limits, ..ctx }, keys, svc, state, &pid).await {
                Ok(Some(done)) => {
                    report.passes += 1;
                    report.ledger_changed |= done.ledger;
                    log_pass(&pid, &done);
                    pass = done;
                }
                Ok(None) => pending = true,
                Err(e) => {
                    warn!(project = %pid, error = %format!("{e:#}"),
                        "off-host files: pass failed; retried next round");
                    pass.failed = 1;
                }
            }
            // Files that failed wait for the next round, and their owners' debts with them.
            if pass.failed > 0 || pass.resolved.down {
                failing.insert(pid.clone());
            } else {
                failing.remove(&pid);
            }
            let again = pass.cut && !pass.stalled();
            if again && !whole {
                // Cut off by its owner's other projects: first in the next turn, a whole one.
                todo.push_front(pid);
                break;
            }
            report.keys_pending |= pending;
            if !pending {
                report.served.insert(pid.clone());
            }
            if !state.turns.is_owed_whole(&owner, &pid) {
                state.turns.reach(&owner, &pid);
            }
            if pass.stalled() && !whole {
                state.turns.owe_whole(&owner, &pid);
            } else {
                state.turns.had_whole(&owner, &pid);
            }
            whole = false;
            if again {
                todo.push_back(pid); // still in the round, so a debt to it is paid in it
            }
            match limits.after(&pass, ctx.limits, start.elapsed()) {
                Some(left) => limits = left,
                None => break,
            }
        }
        state.turns.charge(&owner, start.elapsed(), ctx.limits.wall);
        if !todo.is_empty() {
            ring.push_back((owner, todo));
        }
    }
    if failing.is_empty() {
        state.turns.idle();
    }
    Ok(report)
}

/// `pid`'s pass, if it may run: `Ok(None)` when its data key isn't confirmed yet, a skipped
/// project (deleting, gone, no store) an empty report.
async fn project_pass(
    ctx: FilesCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut FilesState,
    pid: &str,
) -> Result<Option<SendReport>> {
    let Some(gate) = svc.gates().try_enter(pid) else {
        return Ok(Some(SendReport::default()));
    };
    // Under the gate: the row and its generation as of now (P0-KEY-2).
    let Some(project) = ctx.control.get_project(pid)? else {
        return Ok(Some(SendReport::default()));
    };
    let Some(generation) = project.generation.clone() else {
        return Ok(Some(SendReport::default()));
    };
    let Some(store) = svc.pass_store(pid).await? else {
        return Ok(Some(SendReport::default()));
    };
    let inc = Incarnation {
        id: pid.to_string(),
        generation,
        tenant: project.tenant_id.clone(),
    };
    let out = match keys::sealing_key(ctx.control, pid, &inc.generation, keys) {
        Ok(Some(key)) => send_project(ctx, svc, &store, &inc, &key, &gate, state)
            .await
            .map(Some),
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    };
    svc.close_store(store).await;
    let (why, refused) = match &out {
        Ok(Some(done)) => (done.held_up(), done.refused),
        Ok(None) => (Some(WaitingWhy::KeyPending), None),
        Err(_) => (Some(WaitingWhy::SendingFailing), None),
    };
    svc.backup_held_up(pid, why, refused);
    out
}

fn log_pass(pid: &str, r: &SendReport) {
    if r.named + r.stale + r.failed + r.unreadable > 0 || r.refused.is_some() || r.resolved.any() {
        info!(project = %pid, named = r.named, files = r.files, bytes = r.bytes,
            stale = r.stale, failed = r.failed, unreadable = r.unreadable, altered = r.altered,
            unchecked = r.unchecked, refused = ?r.refused,
            resolved = ?r.resolved, "off-host files: pass");
    }
    if r.unchecked > 0 {
        warn!(project = %pid, files = r.unchecked,
            "off-host files: files were backed up with nothing recorded to check their bytes against: whether they are as they were stored isn't known");
    }
}

#[cfg(test)]
#[path = "files_round_tests.rs"]
mod tests;
