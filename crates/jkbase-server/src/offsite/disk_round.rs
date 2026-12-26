//! Whose disk is copied next ([`super::disk_copy`] does the copying): the job's fourth lane.
//!
//! **A lane of its own**, as one copy holds it for a quarter of an hour's reading and then an upload
//! at the job's read limit: hourly index copies mustn't wait for that. **One copy at a time**, so
//! there are never two snapshots: each takes a disk's size of room and doubles the writes of its app.
//!
//! **Shared by owner first** ([`super::copy_turns`]): a turn is one disk of one owner's, and who is
//! next is asked anew after each, so a disk that has just become due waits for at most one turn of
//! each other owner's, however many disks those have. A turn that ran over [`TURN`] twice or more is
//! paid for in turns sat out, whatever came of it: a tenant can make its disk slow to read and hard
//! to compress.
//!
//! **When.** A disk is due a day after its last nightly copy, or at once if that was found bad or is
//! gone. One that failed waits, five minutes and then twice as long each time ([`retry_after`]), so
//! it can't take its owner's turns, or anybody's; it is an error in the log from the second in a row.
//! What is no failure (backups turned off, no disk, today's copies sent) is looked at again a
//! [`TICK`] later. While another snapshot is in place nothing is copied, and nobody is blamed.
//!
//! In memory alone: after a restart all that is due is tried at once, in turn.
//!
//! [`TICK`]: super::TICK

use super::copy_turns::{Owner, Turns};
use super::disk_copy::{Devices, DiskLimits, Outcome, Skip, Stamps};
use super::files_copy::NIGHTLY_EVERY_SECS;
use super::worker::{Worker, now_unix};
use anyhow::Result;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{CopySchedule, Project};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep};
use tracing::{error, info, warn};

/// What a turn may take before it is charged for: as long as a disk may be read.
const TURN: Duration = Duration::from_secs(15 * 60);
/// How soon to look again whether the snapshot in the way has gone.
const OCCUPIED: Duration = Duration::from_secs(60);
const FIRST_RETRY: Duration = Duration::from_secs(5 * 60);
/// Twice in a night, still, for a disk that has failed for long.
const LAST_RETRY: Duration = Duration::from_secs(12 * 60 * 60);

/// How long a disk waits after its `nth` failure in a row, from 1.
fn retry_after(nth: u32) -> Duration {
    let doubled = 2u32.saturating_pow(nth.saturating_sub(1));
    FIRST_RETRY.saturating_mul(doubled).min(LAST_RETRY)
}

/// The devices, once boot has built them: the lane waits for that.
#[derive(Default)]
pub(crate) struct DiskSource {
    devices: OnceLock<Arc<dyn Devices>>,
    set: Notify,
}

impl DiskSource {
    /// Only the first call counts: one set of devices per process.
    pub(super) fn set(&self, devices: Arc<dyn Devices>) {
        let _ = self.devices.set(devices);
        self.set.notify_one();
    }

    /// For the one lane there is.
    async fn wait(&self) -> Arc<dyn Devices> {
        loop {
            if let Some(devices) = self.devices.get() {
                return devices.clone();
            }
            self.set.notified().await;
        }
    }
}

/// Not to be tried before `until`.
struct Wait {
    until: Instant,
    /// In a row.
    failures: u32,
}

/// What carries over between rounds.
#[derive(Default)]
pub(crate) struct DiskState {
    pub(super) limits: DiskLimits,
    turns: Turns<()>,
    waits: HashMap<ItemId, Wait>,
    stamps: Stamps,
}

/// What a round did, in the order it did it.
#[derive(Debug, Default)]
pub(crate) struct DiskReport {
    pub(crate) done: Vec<(String, Outcome)>,
    /// With how many times in a row each has failed now.
    pub(crate) failed: Vec<(String, u32)>,
    /// It ended because a snapshot is in the way.
    pub(crate) occupied: bool,
}

/// A project whose disk's backups are on.
type On = (Project, ItemId);

impl Worker {
    /// The lane: nothing until boot has handed over the devices, then rounds.
    pub(super) async fn disks(&self) {
        let devices = self.disk_source.wait().await;
        loop {
            let mut pause = self.tick;
            if self.check_locks().await {
                let mut state = self.disk_state.lock().await;
                match self.disks_round(&devices, &mut state).await {
                    Ok(r) if r.occupied => pause = pause.min(OCCUPIED),
                    Ok(_) => pause = pause.min(state.next_retry()),
                    Err(e) => {
                        warn!(error = %format!("{e:#}"), "off-host disk copies: round failed; retried next round")
                    }
                }
            }
            sleep(pause).await;
        }
    }

    /// Turns until no disk is due that may be tried now.
    pub(super) async fn disks_round(
        &self,
        devices: &Arc<dyn Devices>,
        state: &mut DiskState,
    ) -> Result<DiskReport> {
        let mut report = DiskReport::default();
        loop {
            // Asked before a turn is given, or it would be lost on an owner who can't use it.
            if devices.occupied().await? {
                report.occupied = true;
                return Ok(report);
            }
            let on = self.disks_on()?;
            state.forget(&on);
            let Some((owner, (project, item))) = self.next_disk(state, on)? else {
                return Ok(report);
            };
            let start = Instant::now();
            let DiskState { limits, stamps, .. } = &mut *state;
            let copied = self
                .copy_disk(devices, limits, &project, item, stamps)
                .await;
            state.turns.charge(&owner, start.elapsed(), TURN);
            let pid = project.id;
            match copied {
                Ok(outcome) => {
                    report.done.push((pid.clone(), outcome));
                    match outcome {
                        Outcome::Copied | Outcome::Repeated => {
                            info!(project = %pid, item = %item, ?outcome, "disk copied off-host");
                            state.waits.remove(&item);
                            self.dirty.set(true);
                        }
                        Outcome::Skipped(Skip::Stopping) => return Ok(report),
                        Outcome::Skipped(Skip::Occupied) => {
                            report.occupied = true;
                            return Ok(report);
                        }
                        Outcome::Skipped(Skip::Off | Skip::NoDisk | Skip::Allowance) => {
                            state.put_off(item, self.tick);
                        }
                    }
                }
                Err(e) => {
                    let nth = state.failed(item);
                    let error = format!("{e:#}");
                    if nth > 1 {
                        error!(project = %pid, item = %item, in_a_row = nth, %error,
                            "off-host disk copy failed again; retried later");
                    } else {
                        warn!(project = %pid, item = %item, %error,
                            "off-host disk copy failed; retried in a few minutes");
                    }
                    report.failed.push((pid, nth));
                }
            }
            // Its record waits for the control store, or a retire note waited for it.
            self.copies_wanted.notify_one();
        }
    }

    fn disks_on(&self) -> Result<Vec<On>> {
        let mut on = Vec::new();
        for project in self.store.list_projects()? {
            let items = self.store.live_backup_items(&project)?;
            let disk = items.into_iter().find(|(_, i)| i.kind == ItemKind::Disk);
            on.extend(disk.map(|(item, _)| (project, item)));
        }
        Ok(on)
    }

    /// The disk whose turn it is, of those due.
    fn next_disk(&self, state: &mut DiskState, on: Vec<On>) -> Result<Option<(Owner, On)>> {
        let projects: Vec<Project> = on.iter().map(|(p, _)| p.clone()).collect();
        let mut on: HashMap<String, On> = on
            .into_iter()
            .map(|(p, i)| (p.id.clone(), (p, i)))
            .collect();
        loop {
            let mut kept_out = false;
            // All of them, due or not: what an owner owes isn't forgotten while its disk waits.
            for (owner, todo) in state.turns.begin(&projects) {
                let mut next = None;
                for pid in todo {
                    if self.is_due(state, &on[&pid].1)? {
                        next = Some(pid);
                        break;
                    }
                }
                let Some(pid) = next else { continue };
                if !state.turns.visit(&owner) {
                    kept_out = true;
                    continue;
                }
                state.turns.reach(&owner, &pid);
                return Ok(on.remove(&pid).map(|due| (owner, due)));
            }
            if !kept_out {
                // One that failed is still due: its owner's debt waits with it.
                if state.waits.values().all(|w| w.failures == 0) {
                    state.turns.idle();
                }
                return Ok(None);
            }
        }
    }

    fn is_due(&self, state: &DiskState, item: &ItemId) -> Result<bool> {
        let waits = state.waits.get(item);
        if waits.is_some_and(|w| Instant::now() < w.until) {
            return Ok(false);
        }
        let (now, nightly) = (now_unix(), Some(CopySchedule::Nightly));
        let last = self.store.latest_backup_copy(item, nightly, now)?;
        // One found bad, or gone, is none.
        let last = last.filter(|c| c.unfit_since().is_none());
        Ok(last.is_none_or(|c| now.saturating_sub(c.taken_unix) >= NIGHTLY_EVERY_SECS))
    }
}

impl DiskState {
    /// Drop what is known of items that aren't live any more. One turned on again is another.
    fn forget(&mut self, on: &[On]) {
        let live: HashSet<ItemId> = on.iter().map(|(_, item)| *item).collect();
        self.waits.retain(|item, _| live.contains(item));
        self.stamps.retain(|item, _| live.contains(item));
    }

    /// Count a failure; how many in a row that makes.
    fn failed(&mut self, item: ItemId) -> u32 {
        let failures = self.waits.get(&item).map_or(0, |w| w.failures) + 1;
        let until = Instant::now() + retry_after(failures);
        self.waits.insert(item, Wait { until, failures });
        failures
    }

    /// Not a failure, nor the end of a row of them.
    fn put_off(&mut self, item: ItemId, by: Duration) {
        let failures = self.waits.get(&item).map_or(0, |w| w.failures);
        let until = Instant::now() + by;
        self.waits.insert(item, Wait { until, failures });
    }

    /// Until the first that waits may be tried. One that may be by now and wasn't isn't due.
    fn next_retry(&self) -> Duration {
        let now = Instant::now();
        let left = self.waits.values().map(|w| w.until - now);
        left.filter(|d| !d.is_zero()).min().unwrap_or(Duration::MAX)
    }
}

#[cfg(test)]
#[path = "disk_round_tests.rs"]
mod tests;
