//! What a server that died in the middle of a disk copy left of its VMs, seen to by the next one before
//! it adopts them (docs/disk-backups-design.md, "If something crashes").
//!
//! - A VM whose disk has no device of a copy is none of this module's business, unless the disk check took
//!   a step for it (`disk_health/ledger.rs`). A copy pauses a VM only while its devices exist, so without
//!   either there is nothing to look for, wait for or write.
//! - Otherwise the VM is resumed if it is paused, and a live device it may be on is made known, as the
//!   server that made it knew it. Adoption takes the VM where it is, and the sweep (`disk_sweep.rs`)
//!   brings it back on to a loop while the server runs, as it does after a copier that gave up.
//! - No VM is stopped here. Adoption stops one that stays paused, as its agent doesn't answer, or one on
//!   a live device that isn't known here. Nothing here writes to a disk, so no slow one leads to that.

use crate::adoption::{proc_alive_at, proc_starttime, socket_peer_pid};
use crate::disk_health::ledger;
use crate::disk_moves::{MARKS, doubt, forget_the_gone};
use crate::ha_lease::DISK_LEASE_TTL;
use crate::platform::{PlatformState, unix_now};
use crate::vm_identity::{VmRole, vm_id};
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use crate::{handoff, rootfs_cas};
use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use jkbase_common::vm_paths;
use jkbase_orch::jailer::API_SOCKET;
use jkbase_orch::pause::{self, Api};
use jkbase_substrate::DataDiskProvider;
use jkbase_substrate::disk_copy::Copies;
use std::panic::resume_unwind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{error, warn};

/// How long a start waits for the VMs with a device of a copy, all at once. Whatever hangs then keeps
/// its thread and that VM's lock, and adoption goes on.
const SETTLE_WAIT: Duration = Duration::from_secs(15);

/// Where the copies of one set of a server's disks are, and where a server of before may have left the
/// VMs of those.
#[derive(Clone)]
pub(crate) struct Site {
    pub copies: Copies,
    pub runtime_dir: PathBuf,
}

impl Site {
    /// The one `id`'s disk belongs to. `None` if that can't be copied, so that nothing can be left.
    pub(crate) async fn of(platform: &Mutex<PlatformState>, id: &str) -> Option<Self> {
        let plat = platform.lock().await;
        Some(Self {
            copies: plat.data_disk.copies_of(id)?.clone(),
            runtime_dir: vm_paths::run(&plat.data_dir, id),
        })
    }

    pub(crate) async fn all(platform: &Mutex<PlatformState>) -> Vec<Self> {
        let plat = platform.lock().await;
        let all = plat.data_disk.all_copies().into_iter();
        all.filter_map(|copies| {
            // Of the roles whose disks these are, any says where: they share a directory.
            let ids = VmRole::ALL.iter().map(|r| vm_id("any", *r));
            let id = ids.into_iter().find(|id| copies.place().is_of(id))?;
            Some(Self {
                copies: copies.clone(),
                runtime_dir: vm_paths::run(&plat.data_dir, &id),
            })
        })
        .collect()
    }
}

/// Before adoption: the VMs that a copy or a step of the disk check may have paused run, and the live
/// devices are known.
pub(crate) async fn settle(platform: &Arc<Mutex<PlatformState>>) {
    settle_by(platform, Path::new(MARKS)).await
}

async fn settle_by(platform: &Arc<Mutex<PlatformState>>, marks: &Path) {
    if let Err(e) = forget_the_gone(marks) {
        warn!(error = %e, "marks of VMs that are gone stay");
    }
    let stepped = ledger::left(marks, unix_now()).unwrap_or_else(|e| {
        error!(error = %e, "which VMs the disk check took a step for can't be told");
        vec![]
    });
    let mut found = Vec::new();
    for site in Site::all(platform).await {
        let mut ids = site.copies.with_devices().unwrap_or_else(|e| {
            error!(error = %e, "devices of disk copies can't be listed");
            vec![]
        });
        for id in stepped.iter().filter(|id| site.copies.place().is_of(id)) {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        if !ids.is_empty() {
            found.push((site, ids));
        }
    }
    if found.is_empty() {
        return;
    }
    let (locks, lease, host, launcher) = {
        let plat = platform.lock().await;
        (
            plat.vm_locks.clone(),
            plat.lease.clone(),
            plat.host_id.clone(),
            Launcher::of(&plat),
        )
    };
    let runtime = tokio::runtime::Handle::current();
    let vms = found.iter().flat_map(|(site, ids)| {
        let vms = left_running(&launcher, &site.runtime_dir, ids);
        vms.into_iter().map(move |vm| (site, vm))
    });
    let each = vms.filter_map(|(site, LeftVm { id, pid, socks })| {
        let lock = locks.try_lock(&id)?;
        let (site, lease, host) = (site.clone(), lease.clone(), host.clone());
        let runtime = runtime.clone();
        Some(settle_within(SETTLE_WAIT, id, move || {
            let is_held = lease.is_held(lock.id(), &host, DISK_LEASE_TTL);
            // Another live server's VM may be in a pause that is meant.
            if runtime.block_on(is_held)? {
                bail!("its disk is another live server's");
            }
            settle_vm(&lock, &site, pid, &socks)
        }))
    });
    join_all(each).await;
}

/// What may be a VM of the server before: that is seen to in [`settle_vm`].
#[derive(Debug, PartialEq, Eq)]
struct LeftVm {
    id: String,
    pid: u32,
    /// Where its Firecracker may listen.
    socks: Vec<PathBuf>,
}

/// Those of `ids`. A jailed Firecracker has no host path in its command line, so the record says which
/// process it is, and its socket is in one of the jails it may be in. The VMM can put another's socket
/// there: only one that `pid` itself answers at is used.
fn left_running(launcher: &Launcher, runtime_dir: &Path, ids: &[String]) -> Vec<LeftVm> {
    let listed = rootfs_cas::list_runtime_firecrackers(runtime_dir);
    let plain = listed.into_iter().filter_map(|(pid, sock)| {
        let id = sock.parent()?.file_name()?.to_string_lossy().into_owned();
        let socks = vec![sock];
        ids.contains(&id).then_some(LeftVm { id, pid, socks })
    });
    let jailed = ids.iter().filter(|id| Launcher::is_jailed(id));
    let jailed = jailed.filter_map(|id| {
        let pid = handoff::read_strict(runtime_dir, id)?.fc_pid;
        let roots = match launcher.chroot_roots(id) {
            Ok(roots) => roots,
            Err(e) => {
                error!(vm = %id, error = %e, "whether the server before left this VM paused can't be told");
                return None;
            }
        };
        let socks = roots.iter().map(|r| r.join(API_SOCKET)).collect();
        let id = id.clone();
        Some(LeftVm { id, pid, socks })
    });
    plain.chain(jailed).collect()
}

/// `work`, which blocks, on one VM. Not waited for beyond `wait`.
async fn settle_within(
    wait: Duration,
    id: String,
    work: impl FnOnce() -> Result<()> + Send + 'static,
) {
    let task = tokio::task::spawn_blocking(work);
    let e = match tokio::time::timeout(wait, task).await {
        Ok(Ok(Ok(()))) => return,
        Ok(Ok(Err(e))) => format!("{e:#}"),
        Ok(Err(e)) => e.to_string(),
        Err(_) => format!("not done after {wait:?}"),
    };
    error!(project = %id, error = %e, "what a disk copy or a step of the disk check left of this VM can't be put right before adoption");
}

fn settle_vm(lock: &VmGuard, site: &Site, pid: u32, socks: &[PathBuf]) -> Result<()> {
    let id = lock.id();
    // No record: it was being hibernated or stopped, and must not be resumed.
    let ours = handoff::read_strict(&site.runtime_dir, id).is_some_and(|rec| {
        rec.loop_dev.is_some() && rec.fc_pid == pid && proc_alive_at(pid, rec.fc_starttime)
    });
    let own = |s: &&PathBuf| ours && socket_peer_pid(s) == Some(pid);
    let Some(sock) = socks.iter().find(own) else {
        return Ok(());
    };
    let api = Api {
        socket: sock.clone(),
        pid: Some(pid),
    };
    let (known, resumed) = side_by_side(
        // Let go of at once, it stays registered if there is a live device: a VM's adoption,
        // hibernation and boot have to know what it is on.
        || site.copies.take_over(id).map(drop),
        || pause::resume_if_paused(&api),
    );
    match resumed {
        Ok(true) => {
            warn!(project = %id, "the server before died in a pause of this VM: resumed");
        }
        Ok(false) => {}
        // It may run all the same: adoption's own check says.
        Err(e) => {
            error!(project = %id, error = %format!("{e:#}"), "whether the server before left this VM paused can't be told");
        }
    }
    known.context("what is left of a disk copy isn't touched")?;
    let starttime = proc_starttime(pid).context("Firecracker is gone")?;
    if doubt(pid, starttime).check().is_err() {
        error!(project = %id, "the server before was killed while it wrote this disk's pages: no copies of it until its app is restarted");
    }
    Ok(())
}

/// Either can hang, the look at the devices and Firecracker's answer, and then the other is done all the
/// same: a VM that is slow to answer may run, and is adopted only on a live device that is known.
fn side_by_side<K: Send, R>(look: impl Fn() -> K + Sync, ask: impl FnOnce() -> R) -> (K, R) {
    std::thread::scope(|s| {
        let known = std::thread::Builder::new().spawn_scoped(s, &look);
        let answer = ask();
        // No thread to be had: one after the other, the VM first.
        let Ok(known) = known else {
            return (look(), answer);
        };
        let known = known.join();
        (known.unwrap_or_else(|p| resume_unwind(p)), answer)
    })
}

/// The loop that adoption is to take for the VM's. The record of a server that died in a move, or
/// whose move failed, can name another. Reads no disk if the record is right.
pub(crate) fn loop_of(disks: &dyn DataDiskProvider, id: &str, pid: u32, recorded: &str) -> String {
    let on = disks
        .copies_of(id)
        .map(|c| c.loop_of(id, pid, Path::new(recorded)));
    match on {
        Some(Ok(Some(dev))) => dev.to_string_lossy().into_owned(),
        // Adoption's own checks refuse it.
        _ => recorded.to_string(),
    }
}

#[cfg(test)]
#[path = "disk_recovery_onbox.rs"]
pub(crate) mod onbox;
#[cfg(test)]
#[path = "disk_recovery_tests.rs"]
pub(crate) mod tests;
