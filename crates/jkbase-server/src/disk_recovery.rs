//! What a server that died in the middle of a disk copy left, put right by the next one before it does
//! anything else (docs/disk-backups-design.md, "If something crashes"): a VM may be paused, or on the
//! copy's live device. [`settle`] brings it back on to a loop that its handoff record names, and
//! adoption then takes it as any other. [`sweep`] removes the devices and areas nobody uses.
//!
//! Nothing here stops a VM. One that can't be brought back isn't on the loop its record names, so
//! adoption refuses it and it boots anew.

use crate::adoption::{proc_alive_at, proc_starttime, socket_peer_pid};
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
use jkbase_substrate::disk_copy::{Leftover, Place, has_open, loop_open_by};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

/// How long the way back is tried before the VM is left to adoption, which stops it.
const BACK_WAIT: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(100);

/// Where this server's copies are made.
pub(crate) fn place(data_dir: &Path) -> Place {
    Place::new(data_dir.join("disk-areas"))
}

/// One disk, and where a server of before may have left its VM.
#[derive(Clone)]
pub(crate) struct Site {
    pub place: Place,
    pub disks: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Site {
    fn of(data_dir: &Path) -> Self {
        Self {
            place: place(data_dir),
            disks: data_dir.join("data-disks"),
            runtime_dir: data_dir.join("run"),
        }
    }

    fn img(&self, id: &str) -> PathBuf {
        self.disks.join(format!("{id}.img"))
    }
}

/// Before adoption: every surviving VM with a disk runs, on a loop, and its record names it. All at
/// once, so that no paused VM waits for another's.
pub(crate) async fn settle(platform: &Arc<Mutex<PlatformState>>) {
    let site = Site::of(&platform.lock().await.data_dir);
    let vms = rootfs_cas::list_runtime_firecrackers(&site.runtime_dir);
    let each = vms.into_iter().filter_map(|(pid, sock)| {
        let id = sock.parent()?.file_name()?.to_string_lossy().into_owned();
        // No record: it was being hibernated or stopped, and must not be resumed.
        let rec = handoff::read_strict(&site.runtime_dir, &id)?;
        rec.loop_dev.as_ref()?;
        let ours = rec.fc_pid == pid
            && proc_alive_at(pid, rec.fc_starttime)
            && socket_peer_pid(&sock) == Some(pid);
        let site = site.clone();
        ours.then_some(async move {
            let vm = id.clone();
            let done = leased(platform, &id, move |lock| settle_vm(&lock, &site, pid, &sock)).await;
            if let Err(e) = done {
                error!(project = %vm, error = %format!("{e:#}"), "a disk copy's VM can't be brought back");
            }
        })
    });
    join_all(each).await;
}

/// After adoption: what is left belongs to no VM.
pub(crate) async fn sweep(platform: &Arc<Mutex<PlatformState>>) {
    let site = Site::of(&platform.lock().await.data_dir);
    let ids = match site.place.left() {
        Ok(ids) => ids,
        Err(e) => return error!(error = %e, "leftovers of disk copies can't be listed"),
    };
    let each = ids.into_iter().map(|id| {
        let site = site.clone();
        async move {
            let swept = leased(platform, &id, move |lock| sweep_disk(&lock, &site)).await;
            match swept {
                Ok(()) => info!(project = %id, "removed what was left of a disk copy"),
                Err(e) => {
                    error!(project = %id, error = %format!("{e:#}"), "leftover of a disk copy stays")
                }
            }
        }
    });
    join_all(each).await;
}

/// Do `work` holding the VM's lock and its disk's lease, so that it is no other live server's.
async fn leased(
    platform: &Arc<Mutex<PlatformState>>,
    id: &str,
    work: impl FnOnce(VmGuard) -> Result<()> + Send + 'static,
) -> Result<()> {
    let (lock, lease, host, held) = {
        let plat = platform.lock().await;
        (
            plat.vm_locks.try_lock(id).context("the VM is busy")?,
            plat.lease.clone(),
            plat.host_id.clone(),
            plat.disk_tokens.contains_key(id),
        )
    };
    let token = match held {
        true => None,
        false => Some(lease.acquire(id, &host, DISK_LEASE_TTL).await?),
    };
    let done = tokio::task::spawn_blocking(move || work(lock)).await;
    if let Some(token) = token {
        lease.release(&token).await?;
    }
    done?
}

/// The records of a VM no server runs yet: adoption writes the holder anew from the handoff record.
struct Handoff<'a>(&'a Site, &'a str);

impl Records for Handoff<'_> {
    fn name(&self, dev: &Path) -> Result<()> {
        name_in_handoff(&self.0.runtime_dir, self.1, dev)
    }
}

pub(crate) fn settle_vm(lock: &VmGuard, site: &Site, pid: u32, sock: &Path) -> Result<()> {
    let (id, img) = (lock.id(), site.img(lock.id()));
    if pause::resume_if_paused(sock)? {
        warn!(project = %id, "the server before died in a pause of this VM: resumed");
    }
    let records = Handoff(site, id);
    let starttime = proc_starttime(pid).context("Firecracker is gone")?;
    if site.place.left()?.iter().any(|l| l == id)
        && let Leftover::Devices(d) = site.place.leftover(id, &img)?
    {
        d.drop_frozen()?;
        let vm = Vm {
            api: sock,
            drive_id: "data",
            records: &records,
            doubt: doubt(&site.runtime_dir, id, pid, starttime),
            budget: pause::BUDGET,
            at: &|_| {},
        };
        let until = Instant::now() + BACK_WAIT;
        while has_open(pid, d.node())? {
            let moved = back(lock, &d, &vm);
            match moved.error {
                None => {}
                Some(e) if moved.on == On::Lost || lost(&e) || Instant::now() > until => {
                    return Err(e.context("the way back"));
                }
                Some(_) => std::thread::sleep(RETRY),
            }
        }
        // Before the devices let go of loop B, which only the VM keeps from then on.
        d.remove()?;
    }
    let Some(on) = loop_open_by(pid, &img)? else {
        bail!("it has no loop of {} open", img.display());
    };
    records.name(&on)
}

/// No try will go better: the VM has to boot anew.
fn lost(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(SubstrateError::WriteLost(_)))
}

pub(crate) fn sweep_disk(lock: &VmGuard, site: &Site) -> Result<()> {
    if let Leftover::Devices(d) = site.place.leftover(lock.id(), &site.img(lock.id()))? {
        d.remove()?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "disk_recovery_onbox.rs"]
mod onbox;
