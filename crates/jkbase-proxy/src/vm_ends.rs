//! The end of a VM, as the visits handed to it see it.
//!
//! A VM that is killed sends no TCP reset, so nothing on the connection ever says that no answer will
//! come. Whoever ends VMs (jkbase-server) says so here, by project. A visit takes the project's
//! [`Life`] when it is given the VM's address, BEFORE it connects, and is told of that life's end only.
//! Said once the VM is dead and before its successor starts, this keeps the two apart though they have
//! the same project and address: a connection made under a life that hasn't ended is to that life's VM.
//!
//! A server that restarts says nothing here: its VMs run on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio_util::sync::CancellationToken;

/// Shared by the proxy and whoever ends VMs. Its lock is a leaf: held for a map access, never across
/// a wait, so it may be used under any other.
#[derive(Clone, Default)]
pub struct VmEnds(Arc<Mutex<HashMap<String, Life>>>);

/// One VM's, from its start (or from its last sleep, for `awake`) on.
#[derive(Clone, Default)]
pub struct Life {
    awake: CancellationToken,
    lasting: CancellationToken,
}

impl VmEnds {
    fn lives(&self) -> MutexGuard<'_, HashMap<String, Life>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The life of the project's VM of now, or of its next one if none runs.
    pub fn life(&self, project_id: &str) -> Life {
        let mut lives = self.lives();
        if let Some(life) = lives.get(project_id) {
            return life.clone();
        }
        lives.entry(project_id.to_string()).or_default().clone()
    }

    /// The project's VM is dead for good: everything it was handed ends. Not to be said again when its
    /// successor starts: visits already wait for that one.
    pub fn over(&self, project_id: &str) {
        let ended = self.lives().remove(project_id);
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
        let slept = (self.lives().get_mut(project_id)).map(|l| std::mem::take(&mut l.awake));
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
        assert_eq!(ends.lives().len(), 2);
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
