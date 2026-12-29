//! The VMs that still hang though the check has no step left for them: for whoever restarts such a VM. That
//! is the mail keeper alone; **the check restarts none.** Each stands in here by the check's own verdict
//! "guest", until the next one about it, so nobody has to ask or count anew whether its steps were taken.
//!
//! What stands in here may be over: right before the restart there is one [`last_look`].

use super::hands::undisturbed_lock;
use super::judge::Signals;
use super::report;
use super::steps::still_hangs;
use super::{Shared, aside::Aside, check::World, vms::Vms};
use crate::platform::PlatformState;
use crate::vm_lock::VmGuard;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};
use tokio::sync::Mutex;
use tracing::info;

/// Why no step follows a "guest".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NoSteps {
    /// The next check may lead to them.
    Now(&'static str),
    /// This hang gets none any more, or none at all.
    Ever(&'static str),
}

impl NoSteps {
    pub(super) fn why(self) -> &'static str {
        match self {
            Self::Now(why) | Self::Ever(why) => why,
        }
    }
}

#[derive(Clone)]
pub(super) struct Hang {
    pub incarnation: u64,
    /// What the verdict was reached by.
    pub seen: Vec<Signals>,
    pub report: PathBuf,
    /// Why it gets no step.
    pub why: &'static str,
    /// It had its [`last_look`], which found a reason to wait. It stands in here all the same, as nobody has
    /// found the VM well.
    pub looked: bool,
}

#[derive(Clone, Default)]
pub(super) struct Left(Arc<StdMutex<HashMap<String, Hang>>>);

impl Left {
    fn all(&self) -> MutexGuard<'_, HashMap<String, Hang>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn put(&self, id: &str, hang: Hang) {
        self.all().insert(id.into(), hang);
    }

    pub(super) fn take(&self, id: &str) -> Option<Hang> {
        self.all().remove(id)
    }

    /// The hang, for the one look it gets.
    fn to_look_at(&self, id: &str) -> Option<Hang> {
        let mut all = self.all();
        let hang = all.get_mut(id).filter(|h| !h.looked)?;
        hang.looked = true;
        Some(hang.clone())
    }

    pub(super) fn keep_only(&self, stays: impl Fn(&str) -> bool) {
        self.all().retain(|id, _| stays(id));
    }

    pub(super) fn has(&self, id: &str, incarnation: u64) -> bool {
        (self.all().get(id)).is_some_and(|h| h.incarnation == incarnation)
    }
}

impl Shared {
    /// Whether the guest of this very VM hangs on its disk and no step is left for it, by the last check.
    pub(crate) fn is_left_hung(&self, id: &str, incarnation: u64) -> bool {
        self.left.has(id, incarnation)
    }

    /// As if a check had found it so.
    #[cfg(test)]
    pub(crate) fn leave_hung(&self, id: &str, incarnation: u64) {
        let hang = Hang {
            incarnation,
            seen: vec![],
            report: "/nonexistent".into(),
            why: "a test",
            looked: false,
        };
        self.left.put(id, hang);
    }
}

/// A VM that hangs still. As long as this is held nobody else is at work on it.
pub(crate) struct StillHung {
    pub vm: VmGuard,
    pub report: Report,
    /// Why the check has no step for it.
    pub no_steps: &'static str,
}

/// The hang's.
pub(crate) struct Report {
    pub path: PathBuf,
    id: String,
    aside: Aside,
}

impl Report {
    pub(crate) async fn note(&self, line: &str) {
        report::add(&self.aside, &self.id, self.path.clone(), line.into()).await;
    }
}

/// Whether `id` may be restarted for its disk: all that the check asks for right before a step holds, and
/// no copy of the disk is at work. That one goes on, as it may be the last there is, and its way back
/// takes the disk off the copy's device; the next "guest" leads here again.
///
/// One look for each verdict. An error: why not now, and nothing was done.
pub(crate) async fn last_look(
    platform: &Arc<Mutex<PlatformState>>,
    id: &str,
) -> Result<StillHung, &'static str> {
    let shared = platform.lock().await.disk_checks.clone();
    let vms = Vms::shared(platform.clone(), &shared);
    let _turn = vms.turns.try_take(id).ok_or("somebody asks it")?;
    let hang = (shared.left.to_look_at(id)).ok_or("it isn't said to hang, or had its look")?;
    let looked = look(platform, &shared, &vms, id, hang).await;
    if let Err(why) = &looked {
        // Once for each verdict.
        info!(vm = %id, why, "disk check: the VM hangs on its disk, and isn't to be started again for it now");
    }
    looked
}

async fn look(
    platform: &Arc<Mutex<PlatformState>>,
    shared: &Shared,
    vms: &Vms,
    id: &str,
    hang: Hang,
) -> Result<StillHung, &'static str> {
    // The rounds may not have seen the switch yet.
    if vms.is_turned_off().await != Some(false) {
        return Err("the check is turned off, or nobody can say");
    }
    let vm = match vms.vm(id).await {
        Ok(vm) if vm.incarnation == hang.incarnation => vm,
        _ => return Err("the VM is changing"),
    };
    still_hangs(vms, &vm, &hang.seen).await?;
    let lock = undisturbed_lock(platform, &vm).await?;
    // Only now can't its fence cut it off any more.
    if !vms.is_where_it_was(&vm).await {
        return Err("it is cut off, or its mailboxes aren't on");
    }
    Ok(StillHung {
        vm: lock,
        report: Report {
            path: hang.report,
            id: id.into(),
            aside: shared.aside.clone(),
        },
        no_steps: hang.why,
    })
}
