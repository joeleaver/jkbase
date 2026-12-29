//! Whose disk is copied next ([`super::disk_copy`] does the copying): the job's fourth lane and fifth.
//!
//! **Lanes of their own**, as one copy holds its lane for up to a quarter of an hour's reading and then
//! for its upload, hours for a big disk at the job's read limit: hourly index copies mustn't wait for
//! that.
//!
//! **Two of them, by size** ([`Size`]): disks with up to [`DiskLimits::small`] in use, and larger ones,
//! each with turns of its own, so that a small disk never waits for a big one's upload. They share one
//! lock ([`Shared::snapshot`]) for as long as a snapshot is in place, so there are never two: each
//! takes a disk's size of room and doubles the writes of its app. For that reading a small disk may
//! wait, once a turn.
//!
//! **A disk is in one lane at a time**: the first to find it due measures it, and it stays there until
//! its copy is made, however it grows or shrinks, so it is copied once. Only one that has outgrown the
//! small lane by the time it would be frozen is handed over, and never back.
//!
//! **Shared by owner first** ([`super::copy_turns`]): a turn is one disk of one owner's, from the look
//! at it to its record, so its reading **and** its upload. Who is next is asked anew after each, so a
//! disk that has just become due waits for at most one turn of each other owner's in its lane, however
//! many disks those have. A turn that took [`DiskLimits::turn`] twice or more, the wait for the
//! other lane's snapshot aside, is paid for in turns sat out, whatever came of it: a tenant can make its
//! disk slow to read and hard to compress.
//!
//! **Mail VMs' disks** go by the same lanes and rules, with nothing to turn on: every one there is
//! ([`Store::mail_disks`]). They take turns apart from their tenant's apps ([`Owner::Mail`]), so
//! neither waits for the other's number of disks, nor pays for its slow ones. Nobody gets such turns by
//! signing up: mailboxes need the operator's approval. While an upgrade of the mail server is under
//! way its disk isn't copied: it may be half of one version and half of the next.
//!
//! **When.** A disk is due a day after its last nightly copy, or at once if that was found bad or is
//! gone. One that failed waits, five minutes and then twice as long each time ([`retry_after`]), so
//! it can't take its owner's turns, or anybody's; it is an error in the log from the second in a row.
//! After an upload that was begun and failed it is [`DiskLimits::send_again`] at least, as the day has
//! only two: an outage of an hour or two costs a disk one of them, not both.
//! One with more in use than can be read in time ([`DiskLimits::readable`]) is refused before it is
//! frozen, an error at once, and looked at again after [`LAST_RETRY`]: it won't get smaller by itself.
//! What is no failure (backups turned off, no disk, today's copies sent, a running VM that isn't to be
//! moved for now) is looked at again a [`TICK`] later; that the day's copies are sent, or that a mail disk
//! is in between, is logged once a day for each disk ([`DiskState::to_say`]). While a snapshot that is
//! neither lane's is in place nothing is copied, and nobody is
//! blamed; an error says so every hour that lasts ([`Stuck`]).
//!
//! In memory alone: after a restart all that is due is tried at once, in turn. Only an upload that
//! came to nothing is still known then, by its row in the store: that wait goes on, from the upload's
//! start, also if it was the restart that cut it off.
//!
//! **A row of ours that can't be read** fails its own disk's copy, like anything else that does, and no
//! other's: a disk whose item, copies or uploads can't be isn't copied, as nobody could tell that it
//! is due, and must be neither taken for off nor for done.
//!
//! [`TICK`]: super::TICK
//! [`DiskLimits::small`]: super::disk_limits::DiskLimits::small
//! [`DiskLimits::turn`]: super::disk_limits::DiskLimits::turn
//! [`DiskLimits::send_again`]: super::disk_limits::DiskLimits::send_again
//! [`DiskLimits::readable`]: super::disk_limits::DiskLimits::readable
//! [`Store::mail_disks`]: jkbase_control::store::Store::mail_disks

use super::copy_turns::{Owner, Turns};
use super::disk_copy::{Devices, Outcome, Shared, Skip, Stage, Turn};
use super::disk_read::Ended;
use super::files_copy::NIGHTLY_EVERY_SECS;
use super::worker::{Worker, now_unix};
use crate::disk_health::moved::{NoAnswer, Refused, SlowAnswer};
use crate::vm_identity::{VmRole, vm_id};
use anyhow::{Context, Result};
use jkbase_backup::ItemId;
use jkbase_common::disk_backup::{DiskAttempt, DiskCopyFailure};
use jkbase_control::store::{CopySchedule, Found, Project};
use jkbase_seal::SealError;
use jkbase_substrate::SubstrateError;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};
use tracing::{error, info, warn};

/// How soon to look again whether the snapshot in the way has gone.
const OCCUPIED: Duration = Duration::from_secs(60);
const FIRST_RETRY: Duration = Duration::from_secs(5 * 60);
/// Twice in a night, still, for a disk that has failed for long.
const LAST_RETRY: Duration = Duration::from_secs(12 * 60 * 60);
/// How long nothing could be copied before that is an error, and between two of those.
const STUCK: Duration = Duration::from_secs(60 * 60);
/// Between two times that the same disk is said to be put off for the same reason.
const SAY_PUT_OFF: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a disk waits after its `nth` failure in a row, from 1.
fn retry_after(nth: u32) -> Duration {
    let doubled = 2u32.saturating_pow(nth.saturating_sub(1));
    FIRST_RETRY.saturating_mul(doubled).min(LAST_RETRY)
}

/// What the owner is told of a copy that failed with `e`.
fn why(e: &anyhow::Error) -> DiskCopyFailure {
    if e.is::<NoAnswer>() {
        return DiskCopyFailure::NoAnswer;
    }
    if e.is::<SlowAnswer>() {
        return DiskCopyFailure::SlowAnswer;
    }
    let seal = e.downcast_ref::<jkbase_backup::Error>();
    match (e.downcast_ref::<Ended>(), e.downcast_ref::<Stage>()) {
        (Some(Ended::TooBig), _) => DiskCopyFailure::TooBig,
        (Some(Ended::TooLong), _) => DiskCopyFailure::TooSlow,
        (Some(Ended::NoRoom), _) => DiskCopyFailure::NoRoom,
        (Some(Ended::Unwritten | Ended::Unsure), _) => DiskCopyFailure::Other,
        (_, Some(Stage::Held)) => DiskCopyFailure::InUse,
        (_, Some(Stage::Read)) => seal.map_or(DiskCopyFailure::Other, of_seal),
        // Nothing of the disk is read yet: it is our devices, or the app's move on to them.
        (_, Some(Stage::Freeze)) if is_full(e) => DiskCopyFailure::NoRoom,
        (_, Some(Stage::Freeze | Stage::Exact)) => DiskCopyFailure::Other,
        (_, Some(Stage::Send)) => DiskCopyFailure::Unsent,
        (_, None) => DiskCopyFailure::Other,
    }
}

/// Whether the snapshot's area found no room.
fn is_full(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    matches!(e.downcast_ref(), Some(SubstrateError::Io(io))
        if matches!(io.kind(), StorageFull | QuotaExceeded))
}

/// What to tell of a seal that failed with `e`: reading the disk and writing the sealed file are one
/// step, and only a failed source is the disk's fault.
fn of_seal(e: &jkbase_backup::Error) -> DiskCopyFailure {
    use jkbase_backup::Error::{Io, Seal, Source};
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    match e {
        Source(_) => DiskCopyFailure::Unreadable,
        Io(io) | Seal(SealError::Io(io)) if matches!(io.kind(), StorageFull | QuotaExceeded) => {
            DiskCopyFailure::NoRoom
        }
        _ => DiskCopyFailure::Other,
    }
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

    /// For one caller, who begins both lanes.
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

/// Which of the two lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Size {
    Small,
    Large,
}

/// Since when no disk could be copied, by either lane, as a snapshot was in the way or the rounds
/// failed.
struct Stuck {
    since: Instant,
    said: Instant,
}

/// What the two lanes share, on their one thread: no borrow is held over an await.
#[derive(Default)]
pub(crate) struct DiskState {
    pub(super) shared: Shared,
    waits: RefCell<HashMap<ItemId, Wait>>,
    /// When a disk was last said to be put off, and why.
    put_off_said: RefCell<HashMap<(ItemId, Skip), Instant>>,
    /// The lane of each disk that was found due, until it is copied.
    sizes: RefCell<HashMap<ItemId, Size>>,
    /// Why a disk's VM wasn't moved when last asked, until it is copied: said once.
    refused: RefCell<HashMap<ItemId, Refused>>,
    /// The large lane was handed a disk.
    handed_over: Notify,
    stuck: Cell<Option<Stuck>>,
}

/// What one lane carries over between rounds.
pub(crate) struct DiskLane {
    size: Size,
    turns: Turns<()>,
}

/// What a round did, in the order it did it.
#[derive(Debug, Default)]
pub(crate) struct DiskReport {
    pub(crate) done: Vec<(String, Outcome)>,
    /// With how many times in a row each has failed now.
    pub(crate) failed: Vec<(String, u32)>,
    /// It ended because this project's snapshot is in the way, and that isn't the other lane's.
    pub(crate) in_the_way: Option<String>,
}

/// A disk that is to be copied.
#[derive(Clone)]
struct On {
    project: Project,
    item: ItemId,
    /// The VM whose disk it is.
    vm: String,
    owner: Owner,
}

/// Whose turn it is, and that its disk is due, or why that can't be told: then that is its turn.
struct Next {
    disk: On,
    due: Result<()>,
}

impl Worker {
    /// Both lanes: nothing until boot has handed over the devices, then rounds.
    pub(super) async fn disks(&self) {
        let devices = self.disk_source.wait().await;
        let state = DiskState::default();
        let lane = |size| self.disk_lane(&devices, &state, size);
        tokio::join!(lane(Size::Small), lane(Size::Large));
    }

    pub(super) async fn disk_lane(
        &self,
        devices: &Arc<dyn Devices>,
        state: &DiskState,
        size: Size,
    ) {
        let mut lane = DiskLane::new(size);
        loop {
            let mut pause = self.tick;
            if self.check_locks().await {
                let round = self.disks_round(devices, state, &mut lane).await;
                let blocked = round.as_ref().map_or(true, |r| r.in_the_way.is_some());
                if let Some(long) = state.stuck_for(blocked, Instant::now()) {
                    let minutes = long.as_secs() / 60;
                    match &round {
                        Ok(r) => error!(
                            minutes,
                            project = r.in_the_way.as_deref(),
                            "off-host disk copies: none could be made for that long; a snapshot that is no copy's is in the way"
                        ),
                        Err(e) => error!(minutes, error = %format!("{e:#}"),
                            "off-host disk copies: none could be made for that long; the last round failed"),
                    }
                }
                match round {
                    Ok(r) if r.in_the_way.is_some() => pause = pause.min(OCCUPIED),
                    Ok(_) => pause = pause.min(state.next_retry(size)),
                    Err(e) => {
                        warn!(error = %format!("{e:#}"), "off-host disk copies: round failed; retried next round")
                    }
                }
            }
            match size {
                Size::Small => tokio::time::sleep(pause).await,
                Size::Large => {
                    let _ = timeout(pause, state.handed_over.notified()).await;
                }
            }
        }
    }

    /// Turns until none of `lane`'s disks is due that may be tried now.
    pub(super) async fn disks_round(
        &self,
        devices: &Arc<dyn Devices>,
        state: &DiskState,
        lane: &mut DiskLane,
    ) -> Result<DiskReport> {
        let mut report = DiskReport::default();
        let ended = self.disk_turns(devices, state, lane, &mut report).await;
        // Records wait for the control store, and a retire note may have waited for a copy. Once a
        // round, as each control store sent is locked for a month; the copies lane looks by itself too.
        let told = |(_, o): &(String, Outcome)| {
            use Outcome::{Copied, Repeated, Skipped};
            matches!(o, Copied | Repeated | Skipped(Skip::Off))
        };
        if report.done.iter().any(told) {
            self.copies_wanted.notify_one();
        }
        ended.map(|()| report)
    }

    async fn disk_turns(
        &self,
        devices: &Arc<dyn Devices>,
        state: &DiskState,
        lane: &mut DiskLane,
        report: &mut DiskReport,
    ) -> Result<()> {
        loop {
            let on = self.disks_on()?;
            state.forget(&on);
            if on.is_empty() && !self.setup.offer_disk_backups {
                lane.turns.idle();
                return Ok(());
            }
            // Asked before a turn is given, or it would be lost on an owner who can't use it. The other
            // lane's own snapshot isn't in the way: the copy waits for that, and then asks. Waiting here
            // too would let a second big disk in between.
            let the_others = || state.shared.snapshot.try_lock().is_err();
            if !the_others() {
                let occupied = devices.occupied().await;
                let occupied = occupied.context("looking for other snapshots")?;
                report.in_the_way = occupied.filter(|_| !the_others());
            }
            if report.in_the_way.is_some() {
                return Ok(());
            }
            let next = self.next_disk(devices, state, lane, on).await;
            let Some(Next { disk, due }) = next else {
                return Ok(());
            };
            let On {
                project,
                item,
                vm: pid,
                owner,
            } = disk;
            let small = Some(state.shared.limits.small);
            let turn = Turn {
                most: small.filter(|_| lane.size == Size::Small),
                ..Turn::default()
            };
            let start = Instant::now();
            let copied = match due {
                Ok(()) => {
                    self.copy_disk(devices, &state.shared, &project, item, &turn)
                        .await
                }
                Err(e) => Err(e.context("can't tell whether it is due")),
            };
            let took = start.elapsed().saturating_sub(turn.waited.get());
            lane.turns.charge(&owner, took, state.shared.limits.turn);
            match copied {
                Ok(outcome) => {
                    report.done.push((pid.clone(), outcome));
                    match outcome {
                        Outcome::Copied | Outcome::Repeated => {
                            info!(project = %pid, item = %item, ?outcome, "disk copied off-host");
                            self.tried(&item, None);
                            state.copied(&item);
                            self.dirty.set(true);
                        }
                        Outcome::Skipped(Skip::Stopping) => return Ok(()),
                        Outcome::Skipped(Skip::Occupied) => {
                            report.in_the_way = turn.in_the_way.take();
                            return Ok(());
                        }
                        Outcome::Skipped(Skip::Grown) => state.hand_over(item),
                        Outcome::Skipped(Skip::Refused(why)) => {
                            if state.is_new(item, why) {
                                info!(project = %pid, item = %item, %why, "off-host disk copy: put off while the VM runs");
                            }
                            state.put_off(item, self.tick);
                        }
                        Outcome::Skipped(
                            why @ (Skip::Off | Skip::NoDisk | Skip::Allowance | Skip::InBetween),
                        ) => {
                            state.put_off(item, self.tick);
                            if let Some(why) = state.to_say(item, why, Instant::now()) {
                                info!(project = %pid, item = %item, why, "off-host disk copy is due and put off");
                            }
                        }
                    }
                }
                Err(e) => {
                    let too_big = e.downcast_ref() == Some(&Ended::TooBig);
                    let at_least = match (too_big, turn.upload_begun.get()) {
                        (true, _) => LAST_RETRY,
                        (_, true) => state.shared.limits.send_again,
                        _ => Duration::ZERO,
                    };
                    let (nth, wait) = state.failed(item, at_least);
                    let minutes = wait.as_secs() / 60;
                    self.tried(&item, Some(why(&e)));
                    let error = format!("{e:#}");
                    if too_big {
                        error!(project = %pid, item = %item, in_a_row = nth, %error,
                            "off-host disk copy refused: the disk is too big for one; looked at again in half a day");
                    } else if nth > 1 {
                        error!(project = %pid, item = %item, in_a_row = nth, %error, again_in_minutes = minutes,
                            "off-host disk copy failed again; retried later");
                    } else {
                        warn!(project = %pid, item = %item, %error, again_in_minutes = minutes,
                            "off-host disk copy failed; retried later");
                    }
                    report.failed.push((pid, nth));
                }
            }
        }
    }

    /// Keep for the owner how a try ended. The copy is done with: not being able to is only logged.
    fn tried(&self, item: &ItemId, failed: Option<DiskCopyFailure>) {
        let attempt = DiskAttempt {
            at_unix: now_unix(),
            failed,
        };
        if let Err(e) = self.store.note_disk_attempt(item, attempt) {
            warn!(item = %item, error = %format!("{e:#}"),
                "off-host disk copy: how it ended couldn't be kept");
        }
    }

    fn disks_on(&self) -> Result<Vec<On>> {
        let mail = self.store.mail_disks()?.into_iter().map(|d| On {
            item: d.item,
            vm: vm_id(&d.project.id, VmRole::Mail),
            owner: match Owner::of(&d.project) {
                Owner::Tenant(t) | Owner::Project(t) | Owner::Mail(t) => Owner::Mail(t),
            },
            project: d.project,
        });
        let mut on: Vec<On> = mail.collect();
        if !self.setup.offer_disk_backups {
            return Ok(on);
        }
        for project in self.store.projects_read()?.read {
            let item = match self.store.live_backup_items(&project)?.disk() {
                // Of the second its copy says that it can't be read.
                Found::One(item, _) | Found::Unread(item) => item,
                Found::None => continue,
            };
            on.push(On {
                item,
                vm: project.id.clone(),
                owner: Owner::of(&project),
                project,
            });
        }
        Ok(on)
    }

    /// The disk whose turn it is, of those due in `lane`.
    async fn next_disk(
        &self,
        devices: &Arc<dyn Devices>,
        state: &DiskState,
        lane: &mut DiskLane,
        on: Vec<On>,
    ) -> Option<Next> {
        let mut on: HashMap<String, On> = on.into_iter().map(|d| (d.vm.clone(), d)).collect();
        loop {
            let mut kept_out = false;
            // All of them, due or not: what an owner owes isn't forgotten while its disk waits.
            for (owner, todo) in lane
                .turns
                .begin_of(on.values().map(|d| (d.owner.clone(), d.vm.clone())))
            {
                let mut next = None;
                for pid in todo {
                    let due = self.is_next(devices, state, lane.size, &on[&pid]).await;
                    if !matches!(due, Ok(false)) {
                        next = Some((pid, due.map(|_| ())));
                        break;
                    }
                }
                let Some((pid, due)) = next else { continue };
                if !lane.turns.visit(&owner) {
                    kept_out = true;
                    continue;
                }
                lane.turns.reach(&owner, &pid);
                return on.remove(&pid).map(|disk| Next { disk, due });
            }
            if !kept_out {
                // One that failed is still due: its owner's debt waits with it.
                if !state.any_failed(lane.size) {
                    lane.turns.idle();
                }
                return None;
            }
        }
    }

    /// Whether the disk is due, and in the lane of `size`: whichever lane asks first of one just due
    /// says which that is. An error if that can't be told, in one lane alone too: the small one, unless
    /// it was in the other. Its copy, once one can be made, finds out if that is the wrong one.
    async fn is_next(
        &self,
        devices: &Arc<dyn Devices>,
        state: &DiskState,
        size: Size,
        On { item, vm, .. }: &On,
    ) -> Result<bool> {
        let due = self.is_due(state, item);
        if let Err(e) = due {
            let its = *(state.sizes.borrow_mut())
                .entry(*item)
                .or_insert(Size::Small);
            return if its == size { Err(e) } else { Ok(false) };
        }
        if !due? {
            return Ok(false);
        }
        if state.size(item).is_none() {
            // No disk, or no answer, is for its copy to find.
            let disk = devices.disk(vm).await.ok().flatten();
            let small = state.shared.limits.small;
            let found = match disk.is_some_and(|d| d.allocated > small) {
                true => Size::Large,
                false => Size::Small,
            };
            // The other lane may have asked at the same time, and even copied it since.
            if let Ok(false) = self.is_due(state, item) {
                return Ok(false);
            }
            state.sizes.borrow_mut().entry(*item).or_insert(found);
        }
        Ok(state.size(item) == Some(size))
    }

    fn is_due(&self, state: &DiskState, item: &ItemId) -> Result<bool> {
        let waits = |w: &Wait| Instant::now() < w.until;
        if state.waits.borrow().get(item).is_some_and(waits) {
            return Ok(false);
        }
        let now = now_unix();
        let last = (self.store).latest_backup_copy(item, Some(CopySchedule::Nightly), now)?;
        let is_fresh = last.is_some_and(|c| now.saturating_sub(c.taken_unix) < NIGHTLY_EVERY_SECS);
        // One found bad, or gone, is none. That takes all the item's rows, so it is asked last.
        if is_fresh && self.store.fit_disk_copy(item, now)?.is_some() {
            return Ok(false);
        }
        // What `waits` forgot in a restart.
        let begun = self.store.unrecorded_upload(item, now)?;
        let wait = state.shared.limits.send_again.as_secs();
        Ok(begun.is_none_or(|t| now.saturating_sub(t) >= wait))
    }
}

impl DiskLane {
    pub(super) fn new(size: Size) -> Self {
        Self {
            size,
            turns: Turns::default(),
        }
    }
}

impl DiskState {
    #[cfg(test)]
    pub(super) fn with(limits: super::disk_limits::DiskLimits) -> Self {
        let mut state = Self::default();
        state.shared.limits = limits;
        state
    }

    fn size(&self, item: &ItemId) -> Option<Size> {
        self.sizes.borrow().get(item).copied()
    }

    /// Drop what is known of items that aren't live any more. One turned on again is another.
    fn forget(&self, on: &[On]) {
        let live: HashSet<ItemId> = on.iter().map(|d| d.item).collect();
        self.waits.borrow_mut().retain(|i, _| live.contains(i));
        self.sizes.borrow_mut().retain(|i, _| live.contains(i));
        self.refused.borrow_mut().retain(|i, _| live.contains(i));
        let mut said = self.put_off_said.borrow_mut();
        said.retain(|(i, _), _| live.contains(i));
        let mut stamps = self.shared.stamps.borrow_mut();
        stamps.retain(|i, _| live.contains(i));
    }

    /// Its next copy may be in the other lane.
    fn copied(&self, item: &ItemId) {
        self.waits.borrow_mut().remove(item);
        self.sizes.borrow_mut().remove(item);
        self.refused.borrow_mut().remove(item);
    }

    /// Whether that isn't why the disk was put off before.
    fn is_new(&self, item: ItemId, why: Refused) -> bool {
        self.refused.borrow_mut().insert(item, why) != Some(why)
    }

    pub(super) fn hand_over(&self, item: ItemId) {
        self.sizes.borrow_mut().insert(item, Size::Large);
        self.handed_over.notify_one();
    }

    /// Count a failure; how many in a row that makes, and how long the disk waits now.
    fn failed(&self, item: ItemId, at_least: Duration) -> (u32, Duration) {
        let mut waits = self.waits.borrow_mut();
        let failures = waits.get(&item).map_or(0, |w| w.failures) + 1;
        let wait = retry_after(failures).max(at_least);
        let until = Instant::now() + wait;
        waits.insert(item, Wait { until, failures });
        (failures, wait)
    }

    /// Not a failure, nor the end of a row of them.
    fn put_off(&self, item: ItemId, by: Duration) {
        let mut waits = self.waits.borrow_mut();
        let failures = waits.get(&item).map_or(0, |w| w.failures);
        let until = Instant::now() + by;
        waits.insert(item, Wait { until, failures });
    }

    /// The reason to log for a disk that is due and was put off at `now` for `why`, if that is one its copy
    /// waits for and it wasn't said in the last day.
    fn to_say(&self, item: ItemId, why: Skip, now: Instant) -> Option<&'static str> {
        let words = match why {
            Skip::Allowance => {
                "the day's copies are sent, of this disk or of all its owner's of its kind, those turned off or deleted included"
            }
            Skip::InBetween => "an upgrade or a restore of its mail server isn't through",
            _ => return None,
        };
        let mut said = self.put_off_said.borrow_mut();
        let last = said.get(&(item, why));
        if last.is_some_and(|at| now - *at < SAY_PUT_OFF) {
            return None;
        }
        said.insert((item, why), now);
        Some(words)
    }

    /// Let what waits be tried now.
    #[cfg(test)]
    pub(super) fn try_all_now(&self) {
        for w in self.waits.borrow_mut().values_mut() {
            w.until = Instant::now();
        }
    }

    /// Whether a disk of the lane of `size` waits after a failure.
    fn any_failed(&self, size: Size) -> bool {
        let waits = self.waits.borrow();
        let mut failed = waits.iter().filter(|(_, w)| w.failures > 0);
        failed.any(|(i, _)| self.size(i) == Some(size))
    }

    /// Until the first that waits in the lane of `size` may be tried. One that may be by now and
    /// wasn't isn't due.
    pub(super) fn next_retry(&self, size: Size) -> Duration {
        let (now, waits) = (Instant::now(), self.waits.borrow());
        let ours = waits.iter().filter(|(i, _)| self.size(i) == Some(size));
        let left = ours.map(|(_, w)| w.until - now);
        left.filter(|d| !d.is_zero()).min().unwrap_or(Duration::MAX)
    }

    /// A round ended at `now`, `blocked` or not. For how long all have been, if that is to be said.
    fn stuck_for(&self, blocked: bool, now: Instant) -> Option<Duration> {
        let was = self.stuck.take().filter(|_| blocked);
        let mut stuck = was.unwrap_or(Stuck {
            since: now,
            said: now,
        });
        let say = now - stuck.said >= STUCK;
        if say {
            stuck.said = now;
        }
        let long = now - stuck.since;
        self.stuck.set(blocked.then_some(stuck));
        say.then_some(long)
    }
}

#[cfg(test)]
#[path = "disk_round_tests.rs"]
mod tests;
