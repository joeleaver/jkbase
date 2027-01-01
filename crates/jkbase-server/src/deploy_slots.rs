//! The slots a deploy boots its VMs in (address and TAP). It takes all it lacks at once, before its
//! commit point: a host without a free one refuses it while there is nothing to undo, and never
//! leaves an app beside a database that got none. The database's own is then held for as long as
//! the app takes to come up.

use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::{VmRole, split_vm_id, vm_id};
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use anyhow::Result;
use jkbase_control::api::{DeployRefused, HostFull};
use jkbase_control::store::{NoFreeSlot, VmAllocation};
use tokio::sync::Mutex;
use tracing::{info, warn};

/// The VMs whose slots a deploy took for them, and that it hasn't begun to boot.
#[derive(Default)]
pub(crate) struct NewSlots {
    app: Option<String>,
    db: Option<String>,
}

impl NewSlots {
    /// The slot of `project_id`'s app VM and, if `dedicated`, its DB VM's, each kept if it has one.
    /// Returns the app's. An error is a refusal, and has taken none.
    pub(crate) fn take(
        &mut self,
        plat: &PlatformState,
        project_id: &str,
        dedicated: bool,
    ) -> Result<VmAllocation> {
        let db_id = vm_id(project_id, VmRole::Db);
        let ids = [project_id, &db_id];
        let ids = if dedicated { &ids[..] } else { &ids[..1] };
        let mut allocs = plat.allocate_vms(ids).map_err(|e| {
            warn!(project = %project_id, error = %e, "deploy refused: no slot for its VMs");
            match e.is::<NoFreeSlot>() {
                true => anyhow::Error::new(HostFull(
                    "the server has no room for another VM at the moment, so nothing was \
                     changed. Please try again in a minute"
                        .into(),
                )),
                false => DeployRefused(format!("project {project_id}: {e:#}; retry deploy")).into(),
            }
        })?;
        for (alloc, created) in &allocs {
            info!(vm = %alloc.project_id, ip = %alloc.ip, created, "VM slot of the deploy");
        }
        let new = |i: usize| allocs.get(i).is_some_and(|(_, created)| *created);
        self.app = new(0).then(|| project_id.to_string());
        self.db = new(1).then_some(db_id);
        Ok(allocs.remove(0).0)
    }

    /// The app VM is the deploy's from here on, up or not.
    pub(crate) fn app_used(&mut self) {
        self.app = None;
    }

    /// The same of the DB VM.
    pub(crate) fn db_used(&mut self) {
        self.db = None;
    }

    /// The deploy of the app VM `app` is the lock of failed: give up what it took and didn't use. A DB
    /// VM with a slot but no disk or image would be woken for nothing.
    pub(crate) async fn give_back(self, app: &VmGuard, platform: &Mutex<PlatformState>) {
        if self.app.is_some() {
            give_up_unused(app, platform).await;
        }
        if let Some(id) = self.db {
            // Held by another: a visitor to a database that was there before wakes it, on this slot, or
            // a drop frees it.
            let held = platform.lock().await.vm_locks.try_lock(&id);
            if let Some(db) = held {
                give_up_unused(&db, platform).await;
            }
        }
    }
}

/// Give up the slot of the VM `vm` is the lock of, unless there is a VM on it after all.
async fn give_up_unused(vm: &VmGuard, platform: &Mutex<PlatformState>) {
    let id = vm.id();
    let launcher = {
        let plat = platform.lock().await;
        // A visitor to a database that was there before may have woken it.
        // The app can't have been: its deploy has the lock, and a wake that deploys it (`Waking`)
        // cleans up itself.
        let state = plat.vm_states.get(id);
        let woken = match split_vm_id(id).1 {
            VmRole::App => state == Some(&VmLifecycle::Waking),
            VmRole::Db | VmRole::Mail => state.is_some(),
        };
        if woken || plat.vms.contains_key(id) {
            return;
        }
        Launcher::of(&plat)
    };
    let freed = match launcher.reap(id).await {
        Ok(()) => platform.lock().await.store.remove_vm_allocation(id),
        Err(e) => Err(anyhow::anyhow!("firecracker: {e}")),
    };
    if let Err(e) = freed {
        warn!(vm = %id, error = %e, "the unused slot of a failed deploy is kept");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_control::store::Store;

    /// A database that was there before, without a slot since a restart, may be woken while the app
    /// comes up. Then the slot is its own, though the deploy fails, from when the wake has its lock.
    #[tokio::test]
    async fn a_slot_whose_vm_was_woken_meanwhile_is_kept() {
        let running = Some(VmLifecycle::Running);
        for (woken, busy, kept) in [
            (None, false, false),
            (running, false, true),
            (None, true, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("s.redb")).unwrap();
            let platform = Mutex::new(PlatformState::for_test(dir.path(), store.clone()));
            let mut slots = NewSlots::default();
            let (app, waking) = {
                let mut plat = platform.lock().await;
                slots.take(&plat, "dslwoken", true).unwrap();
                slots.app_used();
                if let Some(state) = woken {
                    plat.vm_states.insert("dslwoken.db".into(), state);
                }
                let lock = |id| plat.vm_locks.try_lock(id).unwrap();
                (lock("dslwoken"), busy.then(|| lock("dslwoken.db")))
            };
            slots.give_back(&app, &platform).await;
            drop(waking);
            let db = store.get_vm_allocation("dslwoken.db").unwrap();
            assert_eq!(db.is_some(), kept, "{woken:?}, busy: {busy}");
            assert!(store.get_vm_allocation("dslwoken").unwrap().is_some());
        }
    }
}
