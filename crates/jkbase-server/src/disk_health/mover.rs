//! What a move of a VM's disk asks of the check: how the guest was before, and whether it is well after.
//!
//! **It can only cost a copy.** The way back asks nothing in here. It waits for the look after the move
//! there, as it may heal a hang that nobody would then hear of, but never past [`SETTLES`] from the move.
//! So a VM on a copy's device always comes back, whatever is found.
//!
//! **What can't be told is no hang.** A guest that never spoke of its disk, as an older agent doesn't, is
//! moved and copied, and only its silence after the move counts against it.

use super::Shared;
use super::check::{Before, NotNow, Outcome, World, check};
use super::judge::{HANG, LONGEST, Verdict, Why};
use super::moved::{Known, Moves, Way};
use super::vms::Vms;
use crate::offsite::disk_answers::{NoAnswer, SlowAnswer};
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, split_vm_id};
use anyhow::{Result, bail};
use jkbase_control::store::Store;
use jkbase_orch::vm::FcProcess;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::{Instant, sleep, timeout};
use tracing::{error, warn};

/// For the answer before a move, what a sync before a copy may take.
const BASELINE: Duration = Duration::from_secs(3);
/// A mail disk is copied also if it hangs, as that may be the last copy there is; so it is asked until
/// that is told from a slow one.
const BASELINE_MAIL: Duration = LONGEST.saturating_add(Duration::from_secs(30));
const AGAIN: Duration = Duration::from_secs(1);
/// From the move, how long its copy and its way back wait at most for what the look finds. Only a guest
/// that isn't well yet is waited for. That it hangs is told by then, after [`HANG`] and a few seconds for the
/// last question and look, unless somebody was at work on the VM meanwhile, its device still completed
/// earlier writes, or the host's signals came too late to tell. Then the copy is void all the same.
pub(crate) const SETTLES: Duration = HANG.saturating_add(Duration::from_secs(10));
/// How long a guest is looked at after the way back.
const AFTERWARDS: Duration = Duration::from_secs(10 * 60);
const _: () = assert!(AFTERWARDS.as_secs() > 2 * HANG.as_secs());

/// A running VM as it was just before its move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Baseline {
    pub incarnation: u64,
    pub known: Known,
}

/// Why there is none.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoBaseline {
    /// It doesn't run, or somebody has it just now.
    Changes,
    /// Nothing is moved while an answer takes so long.
    Late,
}

/// What the look after a move came to, for the copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seen {
    Counts,
    Hangs,
    /// No proof that it is well, nor that it hangs.
    Not(&'static str),
}

/// Whether a write arrived at the new device. Blocks.
type Arrived = Arc<dyn Fn() -> Result<bool> + Send + Sync>;

/// One look after a move.
struct After<'a> {
    id: &'a str,
    before: Baseline,
    /// Asked if the guest was well before and says so again: only then must there be a write.
    arrived: Option<Arrived>,
}

pub(super) async fn baseline<W: World>(world: &W, id: &str) -> Result<Baseline, NoBaseline> {
    let vm = match world.vm(id).await {
        Ok(vm) => vm,
        Err(NotNow::Changes) => return Err(NoBaseline::Changes),
        Err(NotNow::Hangs) => return Err(NoBaseline::Late),
        Err(NotNow::CutOff(incarnation)) => {
            let known = Known::CutOff;
            return Ok(Baseline { incarnation, known });
        }
    };
    let incarnation = world.incarnation(&vm);
    let found = check(world, id, &Before::default()).await;
    let hangs = found.hangs();
    let known = match found.verdict {
        Verdict::Well => Known::Well,
        Verdict::Failed(_) => Known::Failed,
        Verdict::Guest | Verdict::Silent if hangs => Known::Hung,
        Verdict::CantTell(Why::NoDisk | Why::Odd | Why::Untried(_)) => Known::Unsaid,
        Verdict::CantTell(Why::Changes) => return Err(NoBaseline::Changes),
        Verdict::CantTell(Why::Unclear)
        | Verdict::Slow
        | Verdict::Busy
        | Verdict::Host { .. }
        | Verdict::Guest
        | Verdict::Silent => return Err(NoBaseline::Late),
    };
    // Numbers only grow: the same after the answer as before it, it was that VM's.
    match world.current(id).await == Some(incarnation) {
        true => Ok(Baseline { incarnation, known }),
        false => Err(NoBaseline::Changes),
    }
}

/// Look until it is told whether the guest is well, for as long as anybody waits. Each check in `turns`.
async fn look<W: World>(world: &W, shared: &Shared, after: &After<'_>) -> Seen {
    use Known::{Failed, Unsaid, Well};
    let known = after.before.known;
    if !known.may_be_blamed() {
        return Seen::Counts;
    }
    loop {
        let found = {
            let _turn = shared.turns.take(after.id).await;
            check(world, after.id, &Before::default()).await
        };
        // First, as an answer of another VM says nothing.
        if world.current(after.id).await != Some(after.before.incarnation) {
            return Seen::Not("the VM that was moved is gone");
        }
        let hangs = found.hangs();
        match (known, found.verdict) {
            _ if hangs => return Seen::Hangs,
            (Well, Verdict::Well) => return has_written(after).await,
            (Failed | Unsaid, Verdict::Well | Verdict::Failed(_)) => return Seen::Counts,
            // The new device may be what fails it.
            (Well, Verdict::Failed(_)) => {
                return Seen::Not("its disk fails since the move and didn't before");
            }
            (Unsaid, Verdict::CantTell(Why::NoDisk | Why::Odd | Why::Untried(_))) => {
                return Seen::Counts;
            }
            (_, Verdict::Host { .. }) => return Seen::Not("the host's disk doesn't answer"),
            // Slow, silent for want of a CPU, in somebody's hands, or no longer as before the move.
            _ => sleep(AGAIN).await,
        }
    }
}

/// A guest that says it wrote has. Else it lies, and nothing it says of the disk counts.
async fn has_written(after: &After<'_>) -> Seen {
    let Some(arrived) = after.arrived.clone() else {
        return Seen::Counts;
    };
    match spawn_blocking(move || arrived()).await {
        Ok(Ok(true)) => Seen::Counts,
        Ok(Ok(false)) => Seen::Not("it says it wrote, but no write arrived"),
        _ => Seen::Not("whether a write arrived can't be told"),
    }
}

/// After a hang: no second move, and the operator hears of it. Waits for no disk.
fn blame(moves: &Arc<Moves>, id: &str, fc: &FcProcess, way: Way) {
    let Some(news) = moves.hung(id, fc) else {
        return;
    };
    let role = split_vm_id(id).1;
    error!(vm = %id, ?role, ?way, "disk check: the VM's disk doesn't answer since it was moved for a copy; it isn't moved again until the VM boots anew");
    let moves = moves.clone();
    // Nor does anybody wait for this.
    spawn_blocking(move || moves.keep(news));
}

/// The five-minute check came to `found` for `id`. If that is a hang and the look after a move of it goes
/// on, either way, it is as if that had found it. For whoever has the VM's turn, so that the look says nothing
/// before.
pub(super) fn hangs_meanwhile(moves: &Arc<Moves>, id: &str, found: &Outcome) {
    if !found.hangs() {
        return;
    }
    if let Some((fc, way)) = moves.looked_at(id) {
        blame(moves, id, &fc, way);
    }
}

/// The look after a move there, to its end.
async fn look_there<W: World>(
    world: &W,
    shared: &Shared,
    after: &After<'_>,
    fc: &FcProcess,
    say: watch::Sender<Option<Seen>>,
) {
    let mut found = look(world, shared, after).await;
    // Told by the five-minute check, whose step may have healed it before this look got its turn.
    if shared.moves.has_hung(fc) {
        found = Seen::Hangs;
    }
    // All of it or, if the look is ended before, nothing.
    if found == Seen::Hangs {
        blame(&shared.moves, after.id, fc, Way::There);
    }
    shared.moves.told(after.id, fc, Way::There);
    say.send_replace(Some(found));
}

/// The look after the way back, to its end. The five-minute check may have told of a hang meanwhile.
async fn look_back<W: World>(world: &W, shared: &Shared, after: &After<'_>, fc: &FcProcess) {
    let id = after.id;
    // Nobody can ask one that is cut off, now or in ten minutes.
    if !matches!(world.vm(id).await, Err(NotNow::CutOff(_))) {
        match timeout(AFTERWARDS, look(world, shared, after)).await {
            Ok(Seen::Hangs) => blame(&shared.moves, id, fc, Way::Back),
            Ok(Seen::Counts) => {}
            Ok(Seen::Not(why)) => {
                tracing::debug!(vm = %id, why, "disk check: nothing is known after the way back");
            }
            Err(_) => {
                warn!(vm = %id, "disk check: whether the VM's disk answers since it was moved back can't be told")
            }
        }
    }
    shared.moves.told(id, fc, Way::Back);
}

/// By whom hangs after moves are counted: the tenant, or the project if it has none.
pub(crate) fn owner(store: &Store, id: &str) -> String {
    let project = split_vm_id(id).0;
    let found = store.get_project(project).ok().flatten();
    let tenant = found.and_then(|p| p.tenant_id);
    match tenant {
        Some(t) => format!("tenant {t}"),
        None => format!("project {project}"),
    }
}

/// For whoever moves disks. Cloning shares it.
#[derive(Clone)]
pub(crate) struct Mover {
    vms: Arc<Vms>,
    shared: Shared,
}

impl Mover {
    pub(crate) async fn of(platform: &Arc<Mutex<PlatformState>>) -> Self {
        let shared = platform.lock().await.disk_checks.clone();
        Self {
            vms: Arc::new(Vms::shared(platform.clone(), &shared)),
            shared,
        }
    }

    pub(crate) fn moves(&self) -> &Arc<Moves> {
        &self.shared.moves
    }

    /// Before a move there. No lock is held meanwhile, so the mover looks under it whether this is still
    /// of the VM that runs.
    pub(crate) async fn before(&self, id: &str) -> Result<Baseline, NoBaseline> {
        let within = match split_vm_id(id).1 {
            VmRole::App | VmRole::Db => BASELINE,
            VmRole::Mail => BASELINE_MAIL,
        };
        let asked = async {
            let _turn = self.shared.turns.take(id).await;
            baseline(&*self.vms, id).await
        };
        timeout(within, asked)
            .await
            .unwrap_or(Err(NoBaseline::Late))
    }

    /// After the move there, with no lock held.
    pub(crate) fn after_there(
        &self,
        id: &str,
        fc: FcProcess,
        before: Baseline,
        arrived: impl Fn() -> Result<bool> + Send + Sync + 'static,
    ) -> Look {
        let (this, id) = (self.clone(), id.to_string());
        let (say, seen) = watch::channel(None);
        let moved = Instant::now();
        let task = tokio::spawn(async move {
            let after = After {
                id: &id,
                before,
                arrived: Some(Arc::new(arrived)),
            };
            look_there(&*this.vms, &this.shared, &after, &fc, say).await;
        });
        Look { task, seen, moved }
    }

    /// After the way back, however it went and whoever made it. Nobody waits for it; it ends with the VM.
    /// `owner`: [`owner`].
    pub(crate) fn after_back(&self, id: &str, fc: FcProcess, incarnation: u64, owner: String) {
        let back = self.shared.moves.back(id, &fc, owner);
        if back.in_doubt {
            warn!(vm = %id, "disk check: the VM's disk was moved back before it was told whether it answers since it was moved for a copy; that copy doesn't count");
        }
        let known = back.known;
        let (this, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            let after = After {
                id: &id,
                before: Baseline { incarnation, known },
                arrived: None,
            };
            look_back(&*this.vms, &this.shared, &after, &fc).await;
        });
    }
}

/// The look after a move there. Dropped, it ends.
pub(crate) struct Look {
    task: JoinHandle<()>,
    seen: watch::Receiver<Option<Seen>>,
    moved: Instant,
}

impl Look {
    /// What it found, once that is told. `None` if it isn't by [`SETTLES`] from the move, or the look
    /// panicked.
    async fn found(&self) -> Option<Seen> {
        let mut seen = self.seen.clone();
        let until = self.moved + SETTLES;
        let told = tokio::time::timeout_at(until, seen.wait_for(Option::is_some)).await;
        match told {
            Ok(Ok(found)) => *found,
            Ok(Err(_)) | Err(_) => *self.seen.borrow(),
        }
    }

    /// Whether the copy counts. Waits for a guest that was moved only just now.
    pub(crate) async fn was_well(&self) -> Result<()> {
        match self.found().await {
            Some(Seen::Counts) => Ok(()),
            Some(Seen::Hangs) => Err(NoAnswer.into()),
            Some(Seen::Not(why)) => bail!("{why}"),
            None if self.task.is_finished() => bail!("the look at its guest ended early"),
            None => Err(SlowAnswer.into()),
        }
    }

    /// Before the way back, whatever became of the copy.
    pub(crate) async fn over(&self) {
        self.found().await;
    }
}

impl Drop for Look {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
#[path = "mover_tests.rs"]
pub(crate) mod tests;
