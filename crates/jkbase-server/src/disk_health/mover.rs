//! What a move of a VM's disk asks of the check: how the guest was before, and whether it is well after.
//!
//! **It can only cost a copy.** Nothing in here is asked before the way back or waited for by it, so a VM
//! on a copy's device always comes back, whatever is found.
//!
//! **What can't be told is no hang.** A guest that never spoke of its disk, as an older agent doesn't, is
//! moved and copied, and only its silence after the move counts against it.

use super::Shared;
use super::check::{Before, NotNow, World, check};
use super::judge::{HANG, LONGEST, Verdict, Why};
use super::moved::{Known, Moves, NoAnswer, Way};
use super::vms::Vms;
use crate::platform::PlatformState;
use crate::vm_identity::{VmRole, split_vm_id};
use anyhow::{Result, bail};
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
/// From the move, how long its copy waits at the end of the reading for a guest that isn't well yet. A
/// commit of a sound guest may stall for up to 14 s.
const SETTLES: Duration = Duration::from_secs(20);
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
    let known = match check(world, id, &Before::default()).await.verdict {
        Verdict::Well => Known::Well,
        Verdict::Failed(_) => Known::Failed,
        Verdict::Guest | Verdict::Silent => Known::Hung,
        Verdict::CantTell(Why::NoDisk | Why::Odd | Why::Untried(_)) => Known::Unsaid,
        Verdict::CantTell(Why::Changes) => return Err(NoBaseline::Changes),
        Verdict::CantTell(Why::Unclear) | Verdict::Slow | Verdict::Busy | Verdict::Host { .. } => {
            return Err(NoBaseline::Late);
        }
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
        let verdict = {
            let _turn = shared.turns.take(after.id).await;
            check(world, after.id, &Before::default()).await.verdict
        };
        // First, as an answer of another VM says nothing.
        if world.current(after.id).await != Some(after.before.incarnation) {
            return Seen::Not("the VM that was moved is gone");
        }
        match (known, verdict) {
            (_, Verdict::Guest | Verdict::Silent) => return Seen::Hangs,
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
            // Slow, in somebody's hands, or no longer as before the move.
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

/// After a hang: no second move, and the operator hears of it.
fn blame(moves: &Moves, id: &str, fc: &FcProcess, way: Way) {
    if moves.hung(id, fc) {
        let role = split_vm_id(id).1;
        error!(vm = %id, ?role, ?way, "disk check: the VM's disk doesn't answer since it was moved for a copy; it isn't moved again until the VM boots anew");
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
            let found = look(&*this.vms, &this.shared, &after).await;
            if found == Seen::Hangs {
                let moves = this.shared.moves.clone();
                let _ = spawn_blocking(move || blame(&moves, &id, &fc, Way::There)).await;
            }
            say.send_replace(Some(found));
        });
        Look { task, seen, moved }
    }

    /// After the way back, however it went. Nobody waits for it; it ends with the VM.
    pub(crate) fn after_back(&self, id: &str, fc: FcProcess, incarnation: u64) {
        let (this, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            // Nobody can ask it, now or in ten minutes.
            if let Err(NotNow::CutOff(_)) = this.vms.vm(&id).await {
                return;
            }
            let known = this.shared.moves.known(&id, &fc);
            // A server before this one moved it: what is seen now is all there is to go by.
            let known = known.unwrap_or(Known::Unsaid);
            let after = After {
                id: &id,
                before: Baseline { incarnation, known },
                arrived: None,
            };
            let found = timeout(AFTERWARDS, look(&*this.vms, &this.shared, &after)).await;
            match found {
                Ok(Seen::Hangs) => {
                    let moves = this.shared.moves.clone();
                    let _ = spawn_blocking(move || blame(&moves, &id, &fc, Way::Back)).await;
                }
                Ok(Seen::Counts) => {}
                Ok(Seen::Not(why)) => {
                    tracing::debug!(vm = %id, why, "disk check: nothing is known after the way back");
                }
                Err(_) => {
                    warn!(vm = %id, "disk check: whether the VM's disk answers since it was moved back can't be told")
                }
            }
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
    /// Whether the copy counts. Waits for a guest that was moved only just now.
    pub(crate) async fn was_well(&self) -> Result<()> {
        let mut seen = self.seen.clone();
        let until = self.moved + SETTLES;
        let told = tokio::time::timeout_at(until, seen.wait_for(Option::is_some)).await;
        let found = match told {
            Ok(Ok(found)) => *found,
            // Not in time, or the look panicked.
            Ok(Err(_)) => None,
            Err(_) => *self.seen.borrow(),
        };
        match found {
            Some(Seen::Counts) => Ok(()),
            Some(Seen::Hangs) => Err(NoAnswer.into()),
            Some(Seen::Not(why)) => bail!("{why}"),
            None => bail!("its guest wasn't well yet when the disk was read"),
        }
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
