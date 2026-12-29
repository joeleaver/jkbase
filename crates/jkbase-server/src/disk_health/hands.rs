//! The real [`Hands`]: the only code of the check that takes a VM's lock and does something to the VM. For a
//! restart, which isn't the check's, it only gets the lock.
//!
//! **No VM stays paused.** The pause is a move's (`jkbase_orch::pause`): a thread of its own resumes the VM
//! when the time is up, whatever the work does. It is on a blocking thread that owns the lock, so a caller
//! that goes away changes nothing. A planned stop waits for it (`disk_moves::no_more_pauses`), a VM that
//! doesn't say it runs is [seen to](not_left_paused), and after a crash the next server resumes it
//! (`disk_recovery::settle`), which the [ledger](super::ledger) names it to.

use super::aside::Aside;
use super::ledger::Ledger;
use super::moved::Known;
use super::report;
use super::steps::{Did, Hands};
use super::vms::{Vm, Vms, undisturbed};
use crate::disk_moves::{On, pause_and_resume};
use crate::disk_recovery::Site;
use crate::disk_sweep::{Running, not_left_paused, sweep_disk_after};
use crate::platform::{PlatformState, unix_now};
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tracing::warn;

pub(super) struct VmHands {
    pub vms: Arc<Vms>,
    pub platform: Arc<Mutex<PlatformState>>,
    pub ledger: Arc<Ledger>,
    pub aside: Aside,
    pub id: String,
    /// The hang's report.
    pub path: PathBuf,
}

/// To be asked with the VM's lock held.
fn is_still(plat: &PlatformState, vm: &Vm) -> Result<()> {
    if undisturbed(plat, &vm.id) != Some(vm.incarnation) {
        bail!("the VM is changing");
    }
    Ok(())
}

/// The lock of `vm` for its restart, which is the caller's to do. Waits for nobody's.
pub(super) async fn undisturbed_lock(
    platform: &Mutex<PlatformState>,
    vm: &Vm,
) -> Result<VmGuard, &'static str> {
    let plat = platform.lock().await;
    let lock = plat.vm_locks.try_lock(&vm.id).ok_or("the VM is busy")?;
    is_still(&plat, vm).map_err(|_| "the VM is changing")?;
    let copies = plat.data_disk.copies_of(&vm.id);
    if copies.is_some_and(|c| c.is_at_work(&vm.id)) {
        return Err("a copy of its disk goes on");
    }
    Ok(lock)
}

impl VmHands {
    async fn paused(&self, vm: &Vm) -> Result<Did> {
        let site = Site::of(&self.platform, &vm.id).await;
        let runtime_dir = site.context("its disk can't be moved")?.runtime_dir;
        let (lock, running) = {
            let plat = self.platform.lock().await;
            let lock = plat.vm_locks.try_lock(&vm.id).context("the VM is busy")?;
            is_still(&plat, vm)?;
            let running = Running::of(&plat, &vm.id, runtime_dir, Handle::current());
            (lock, running.context("the VM doesn't run")?)
        };
        let (ledger, id, fc) = (self.ledger.clone(), vm.id.clone(), vm.fc);
        let work = move || {
            let mut is_noted = None;
            let note = || {
                let noted = ledger.begin(&id, &fc, unix_now());
                is_noted = Some(noted.is_ok());
                noted
            };
            let moved = pause_and_resume(&lock, &running.api, note);
            if moved.on == On::Lost {
                not_left_paused(&id, &running);
            }
            drop(lock);
            let wrong = moved.error.map(|e| format!("{e:#}"));
            if is_noted == Some(true) && moved.pause.is_none() {
                // Not taken back: what fails like this may do so at every try.
                warn!(vm = %id, error = wrong.as_deref(), "disk check: the VM wasn't paused after all, and this hang gets no other step");
            }
            match moved.pause {
                None if is_noted == Some(false) => Did::Never(wrong.unwrap_or_default()),
                None => Did::Not(wrong.unwrap_or_default()),
                Some(_) => Did::Made(wrong),
            }
        };
        Ok(tokio::task::spawn_blocking(work).await?)
    }
}

impl Hands for VmHands {
    type World = Vms;

    fn world(&self) -> &Vms {
        &self.vms
    }

    async fn pause_and_resume(&self, vm: &Vm) -> Did {
        let did = self.paused(vm).await;
        did.unwrap_or_else(|e| Did::Not(format!("{e:#}")))
    }

    /// The copy ends as for an app that gets up during it: its copier has no say any more. So if this try
    /// fails the sweeper goes on with it.
    async fn off_the_copy(&self, vm: &Vm) -> Did {
        let Some(site) = Site::of(&self.platform, &vm.id).await else {
            return Did::Not("its disk can't be moved".into());
        };
        let has_ended = Arc::new(AtomicBool::new(false));
        let (v, ended) = (vm.clone(), has_ended.clone());
        let end_copy = move |plat: &PlatformState| {
            is_still(plat, &v)?;
            let copies = plat.data_disk.copies_of(&v.id).context("no copies")?;
            // The first reason given is the one that is told.
            copies.void(&v.id, "its guest stopped answering for its disk");
            copies.void_for_run(&v.id);
            ended.store(true, SeqCst);
            Ok(())
        };
        let done = sweep_disk_after(&self.platform, &site, &vm.id, end_copy).await;
        let wrong = match done {
            Ok(true) => None,
            Ok(false) => Some("another was first".to_string()),
            Err(e) => Some(format!("{e:#}")),
        };
        match has_ended.load(SeqCst) {
            true => Did::Made(wrong),
            false => Did::Not(wrong.unwrap_or_default()),
        }
    }

    fn is_copied_hung(&self, vm: &Vm) -> bool {
        self.vms.moves.known(&vm.id, &vm.fc) == Some(Known::Hung)
    }

    fn is_off(&self) -> bool {
        self.vms.is_off()
    }

    async fn report(&self, line: String) {
        report::add(&self.aside, &self.id, self.path.clone(), line).await;
    }
}

#[cfg(test)]
#[path = "hands_tests.rs"]
mod tests;
