//! What a server that died in the middle of a disk copy left, put right by the next one before it does
//! anything else (docs/disk-backups-design.md, "If something crashes"): a VM may be paused, or on the
//! copy's live device. [`settle`] brings it back on to a loop that its handoff record names, and
//! adoption then takes it as any other. The devices and areas nobody uses are the sweep's
//! (`disk_sweep.rs`).
//!
//! A VM that can't be brought back isn't on the loop its record names, so adoption refuses it and it
//! boots anew. Only one that isn't settled in time is stopped here: a start waits for no disk.

use crate::adoption::{proc_alive_at, proc_starttime, reap_runtime_fc, socket_peer_pid};
use crate::disk_moves::records::name_in_handoff;
use crate::disk_moves::{On, Records, Vm, back, doubt};
use crate::ha_lease::DISK_LEASE_TTL;
use crate::platform::PlatformState;
use crate::vm_lock::VmGuard;
use crate::{handoff, rootfs_cas};
use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use jkbase_orch::pause;
use jkbase_substrate::SubstrateError;
use jkbase_substrate::disk_copy::{Copies, CopyDevices, has_open, loop_open_by};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{error, warn};

/// How long the way back is tried before the VM is left to adoption, which stops it.
const BACK_WAIT: Duration = Duration::from_secs(10);
/// How long a start waits for one VM, whatever hangs. All are settled at once.
const SETTLE_WAIT: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_millis(100);
/// For the last look of somebody who has no business with a device, as udev.
pub(crate) const LOOK_WAIT: Duration = Duration::from_millis(200);

/// Where a server's copies are, and where one of before may have left its VMs.
#[derive(Clone)]
pub(crate) struct Site {
    pub copies: Copies,
    pub runtime_dir: PathBuf,
}

impl Site {
    /// `None` if this server's disks can't be copied, so that nothing can be left.
    pub(crate) async fn of(platform: &Mutex<PlatformState>) -> Option<Self> {
        let plat = platform.lock().await;
        Some(Self {
            copies: plat.data_disk.copies()?.clone(),
            runtime_dir: plat.data_dir.join("run"),
        })
    }
}

/// What a start and the thread that settles one VM tell each other.
#[derive(Default)]
pub(crate) struct Settling {
    /// The disk is ours, so its VM isn't another live server's.
    begun: AtomicBool,
    /// The start went on without it.
    given_up: AtomicBool,
}

/// Before adoption: every surviving VM with a disk runs, on a loop, and its record names it.
pub(crate) async fn settle(platform: &Arc<Mutex<PlatformState>>) {
    let Some(site) = Site::of(platform).await else {
        return;
    };
    let vms = rootfs_cas::list_runtime_firecrackers(&site.runtime_dir);
    let each = vms.into_iter().filter_map(|(pid, sock)| {
        let id = sock.parent()?.file_name()?.to_string_lossy().into_owned();
        // No record: it was being hibernated or stopped, and must not be resumed.
        let rec = handoff::read_strict(&site.runtime_dir, &id)?;
        rec.loop_dev.as_ref()?;
        let ours = rec.fc_pid == pid
            && proc_alive_at(pid, rec.fc_starttime)
            && socket_peer_pid(&sock) == Some(pid);
        let (site, api) = (site.clone(), sock.clone());
        ours.then(|| {
            settle_within(platform, SETTLE_WAIT, id, pid, sock, move |lock, s| {
                settle_vm(lock, &site, pid, &api, s)
            })
        })
    });
    join_all(each).await;
}

/// `work` on one VM. After `wait` the VM is stopped, and the disk stays locked until the work ends.
async fn settle_within(
    platform: &Arc<Mutex<PlatformState>>,
    wait: Duration,
    id: String,
    pid: u32,
    sock: PathBuf,
    work: impl FnOnce(&VmGuard, &Settling) -> Result<()> + Send + 'static,
) {
    let settling = Arc::new(Settling::default());
    let (s, plat, vm) = (settling.clone(), platform.clone(), id.clone());
    // A task of its own: it has to release the lease however long it takes.
    let task = tokio::spawn(async move {
        leased(&plat, &vm, move |lock| {
            if s.given_up.load(Ordering::SeqCst) {
                bail!("too late");
            }
            s.begun.store(true, Ordering::SeqCst);
            work(&lock, &s)
        })
        .await
    });
    match tokio::time::timeout(wait, task).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => {
            error!(project = %id, error = %format!("{e:#}"), "a disk copy's VM can't be brought back")
        }
        Ok(Err(e)) => error!(project = %id, error = %e, "settling a disk copy's VM"),
        Err(_) => {
            settling.given_up.store(true, Ordering::SeqCst);
            error!(project = %id, "a disk copy's VM isn't brought back in time");
            if settling.begun.load(Ordering::SeqCst) {
                // Adoption would take the lease for another live server's, and leave the VM.
                let runtime_dir = platform.lock().await.data_dir.join("run");
                reap_runtime_fc(pid, &sock).await;
                handoff::remove(&runtime_dir, &id);
            }
        }
    }
}

/// Do `work` holding the VM's lock and its disk's lease, so that it is no other live server's. Not to
/// be dropped: the lease would stay.
pub(crate) async fn leased(
    platform: &Arc<Mutex<PlatformState>>,
    id: &str,
    work: impl FnOnce(VmGuard) -> Result<()> + Send + 'static,
) -> Result<()> {
    let (lock, lease, host, held, copies) = {
        let plat = platform.lock().await;
        (
            plat.vm_locks.try_lock(id).context("the VM is busy")?,
            plat.lease.clone(),
            plat.host_id.clone(),
            plat.disk_tokens.contains_key(id),
            plat.data_disk.copies().cloned(),
        )
    };
    let token = match (held, copies.and_then(|c| c.take_lease(id))) {
        (true, by_copy) => by_copy,
        (false, Some(by_copy)) => Some(by_copy),
        (false, None) => Some(lease.acquire(id, &host, DISK_LEASE_TTL).await?),
    };
    let done = tokio::task::spawn_blocking(move || work(lock)).await;
    if let Some(token) = token {
        lease.release(&token).await?;
    }
    done?
}

/// The records of a VM no server runs yet: adoption writes the holder anew from the handoff record.
struct Handoff<'a>(&'a Site, &'a str, &'a Settling);

impl Records for Handoff<'_> {
    fn name(&self, dev: &Path) -> Result<()> {
        if self.2.given_up.load(Ordering::SeqCst) {
            bail!("the start went on without this VM");
        }
        name_in_handoff(&self.0.runtime_dir, self.1, dev)
    }
}

pub(crate) fn settle_vm(
    lock: &VmGuard,
    site: &Site,
    pid: u32,
    sock: &Path,
    settling: &Settling,
) -> Result<()> {
    let (id, img) = (lock.id(), site.copies.img(lock.id()));
    if pause::resume_if_paused(sock)? {
        warn!(project = %id, "the server before died in a pause of this VM: resumed");
    }
    let records = Handoff(site, id, settling);
    let starttime = proc_starttime(pid).context("Firecracker is gone")?;
    let doubt = doubt(pid, starttime);
    match site.copies.take_over(id, LOOK_WAIT) {
        Ok(taken) => {
            if let Some(d) = taken.as_ref().and_then(|t| t.devices.as_ref()) {
                let vm = Vm {
                    api: sock,
                    drive_id: "data",
                    records: &records,
                    doubt: doubt.clone(),
                    budget: pause::BUDGET,
                    at: &|_| {},
                };
                bring_back(lock, d, pid, &vm, BACK_WAIT, &settling.given_up)?;
                // Before the devices let go of loop B, which only the VM keeps from then on.
                if let Err(e) = d.remove_within(LOOK_WAIT) {
                    warn!(project = %id, error = %e, "the devices of a disk copy stay for now");
                }
            }
        }
        // No matter for a VM that is on a loop.
        Err(e) => error!(project = %id, error = %e, "what is left of a disk copy isn't touched"),
    }
    let Some(on) = loop_open_by(pid, &img)? else {
        bail!("it has no loop of {} open", img.display());
    };
    records.name(&on)?;
    if doubt.check().is_err() {
        error!(project = %id, "the server before was killed while it wrote this disk's pages: no copies of it until its app is restarted");
    }
    Ok(())
}

/// Move the VM off the live device on to loop B, if it is there. Tried for `wait`, once at least.
pub(crate) fn bring_back(
    lock: &VmGuard,
    d: &CopyDevices,
    pid: u32,
    vm: &Vm<'_>,
    wait: Duration,
    given_up: &AtomicBool,
) -> Result<()> {
    let until = Instant::now() + wait;
    if let Err(e) = d.drop_frozen() {
        // If it is ours, the way back refuses. If not, it is in nobody's way.
        warn!(project = %lock.id(), error = %e, "the frozen device of a disk copy stays");
    }
    while has_open(pid, d.node())? {
        if given_up.load(Ordering::SeqCst) {
            bail!("given up");
        }
        let moved = back(lock, d, vm);
        match moved.error {
            None => {}
            Some(e) if moved.on == On::Lost || lost(&e) || Instant::now() >= until => {
                return Err(e.context("the way back"));
            }
            Some(_) => std::thread::sleep(RETRY),
        }
    }
    Ok(())
}

/// No try will go better: the VM has to boot anew.
fn lost(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(SubstrateError::WriteLost(_)))
}

#[cfg(test)]
#[path = "disk_recovery_onbox.rs"]
mod onbox;
#[cfg(test)]
#[path = "disk_recovery_tests.rs"]
mod tests;
