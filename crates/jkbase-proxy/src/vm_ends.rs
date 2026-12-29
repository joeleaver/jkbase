//! The end of a VM, as the visits handed to it see it.
//!
//! A VM that is killed sends no TCP reset, so nothing on the connection ever says that no answer will
//! come. Whoever ends VMs (jkbase-server) says so here, by project. A visit takes the project's
//! [`Life`] when it is given the VM's address, BEFORE it connects, and is told of that life's end only.
//! Said once the VM is dead and before its successor starts, this keeps the two apart though they have
//! the same project and address: a connection made under a life that hasn't ended is to that life's VM.
//!
//! A deploy keeps the route while it swaps the VM, so for a while nobody is at the address. Whoever swaps
//! it holds a [`Gap`] open meanwhile, and a visit that finds nobody waits for the gap's end.
//!
//! A server that restarts says nothing here: its VMs run on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio_util::sync::CancellationToken;

/// Shared by the proxy and whoever ends VMs. Its lock is a leaf: held for a map access, never across
/// a wait, so it may be used under any other.
#[derive(Clone, Default)]
pub struct VmEnds(Arc<Mutex<Known>>);

#[derive(Default)]
struct Known {
    lives: HashMap<String, Life>,
    /// By project, cancelled at the gap's end.
    gaps: HashMap<String, CancellationToken>,
}

/// One VM's, from its start (or from its last sleep, for `awake`) on.
#[derive(Clone, Default)]
pub struct Life {
    awake: CancellationToken,
    lasting: CancellationToken,
    /// The gap that was open when this was handed out.
    gap: Option<CancellationToken>,
}

/// Between a project's old VM and the next, until this is dropped.
pub struct Gap {
    ends: VmEnds,
    project: String,
    over: CancellationToken,
}

impl Drop for Gap {
    fn drop(&mut self) {
        self.ends.known().gaps.remove(&self.project);
        self.over.cancel();
    }
}

impl VmEnds {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The life of the project's VM of now, or of its next one if none runs.
    pub fn life(&self, project_id: &str) -> Life {
        let mut known = self.known();
        let gap = known.gaps.get(project_id).cloned();
        let life = match known.lives.get(project_id) {
            Some(life) => life.clone(),
            None => (known.lives.entry(project_id.to_string()).or_default()).clone(),
        };
        Life { gap, ..life }
    }

    /// The project's VM is about to be stopped for a next one at the same route. To be opened before the
    /// old one's end is told, by the holder of the VM's lock (one gap per project), and dropped once the
    /// next is up, or the route is gone because there is none.
    pub fn gap(&self, project_id: &str) -> Gap {
        let over = CancellationToken::new();
        let mut known = self.known();
        known.gaps.insert(project_id.to_string(), over.clone());
        Gap {
            ends: self.clone(),
            project: project_id.to_string(),
            over,
        }
    }

    /// The project's VM is dead for good: everything it was handed ends. Not to be said again when its
    /// successor starts: visits already wait for that one.
    pub fn over(&self, project_id: &str) {
        let ended = self.known().lives.remove(project_id);
        if let Some(life) = ended {
            life.awake.cancel();
            life.lasting.cancel();
        }
    }

    /// The project's VM sleeps, and a snapshot has its connections. Visits still without an answer end.
    /// Begun answers and WebSockets stay: they go on if the snapshot is restored, and end with
    /// [`Self::over`] if it isn't. Told now, event streams and WebSockets would connect anew at once,
    /// and no app with an open page would ever stay asleep.
    pub fn asleep(&self, project_id: &str) {
        let slept = (self.known().lives.get_mut(project_id)).map(|l| std::mem::take(&mut l.awake));
        if let Some(awake) = slept {
            awake.cancel();
        }
    }
}

impl Life {
    /// Until the VM no longer runs, asleep or dead.
    pub(crate) async fn stopped(&self) {
        self.awake.cancelled().await
    }

    pub fn has_stopped(&self) -> bool {
        self.awake.is_cancelled()
    }

    /// Whether it was handed out between two VMs.
    pub fn in_gap(&self) -> bool {
        self.gap.is_some()
    }

    /// Until the gap it was handed out in is over, at once if in none.
    pub(crate) async fn gap_over(&self) {
        if let Some(gap) = &self.gap {
            gap.cancelled().await;
        }
    }

    /// Cancelled once the VM is dead for good.
    pub fn over(&self) -> CancellationToken {
        self.lasting.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_is_told_to_that_life_only() {
        let ends = VmEnds::default();
        let (first, other) = (ends.life("a"), ends.life("b"));
        ends.over("a");
        assert!(first.has_stopped() && first.over().is_cancelled());
        let next = ends.life("a");
        for life in [&next, &other] {
            assert!(!life.has_stopped() && !life.over().is_cancelled());
        }
        // Nobody visited since: nothing to tell, nothing kept.
        ends.over("unknown");
        ends.asleep("unknown");
        assert_eq!(ends.known().lives.len(), 2);
    }

    #[test]
    fn what_a_sleep_leaves_open_ends_with_the_vm() {
        let ends = VmEnds::default();
        let before = ends.life("a");
        ends.asleep("a");
        assert!(before.has_stopped() && !before.over().is_cancelled());
        let restored = ends.life("a");
        assert!(!restored.has_stopped());
        ends.over("a");
        assert!(restored.has_stopped() && before.over().is_cancelled());
    }
}
