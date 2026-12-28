//! The real devices of disk copies ([`Devices`]): snapshots of the disks of the VMs this server runs,
//! and of those asleep or stopped. What a copy does with them is `offsite/disk_copy.rs`'s, what must
//! hold about them `jkbase_substrate::disk_copy`'s (docs/disk-backups-design.md).
//!
//! **All of it runs on the server's main runtime.** The job that asks is on a thread of the lowest
//! priority, where a VM's pause would last as long as the host is busy. So each call is a task there
//! ([`on_main`]) that goes to its end whoever still waits for it, and what it made for a caller that is
//! gone is undone.
//!
//! **Who ends a snapshot:** [`DiskCopier::clear`], after a freeze that failed as after a [`Hold`]'s end,
//! with the same call as the sweeper ([`sweep_disk`]). There is no other way back. The copier's sign of
//! life ([`AtWork`]) goes first, so whatever stops this, a panic too, the sweeper goes on with it.
//!
//! **The VM's lock** is taken for the freeze and for the way back, never for the reading. It is tried,
//! not queued for: [`lock_vm`](crate::vm_lock::lock_vm) would call off a sleep, and a copy is no reason
//! to keep an app awake. Nothing is held while waiting for it but a preparation, which gives way to a
//! boot by itself.
//!
//! [`Hold`]: crate::offsite::disk_copy::Hold

mod hold;

use crate::agent_client::sync_agent;
use crate::disk_moves::{LEAVING, On, Vm, doubt, there};
use crate::disk_recovery::Site;
use crate::disk_sweep::{Running, not_left_paused, sweep_disk};
use crate::ha_lease::DISK_LEASE_TTL;
use crate::offsite::Offsite;
use crate::offsite::disk_copy::{Devices, Disk, Frozen, NotFrozen, Stamp, Whose};
use crate::platform::PlatformState;
use crate::sleeps::Writing;
use crate::vm_identity::{VmRole, split_vm_id, vm_id};
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, anyhow, bail};
use futures_util::future::BoxFuture;
use hold::{Holding, on_main};
use jkbase_common::storage::app_disk_bytes;
use jkbase_common::vm_paths;
use jkbase_orch::pause;
use jkbase_substrate::disk_copy::{AtWork, Copies, CopyDevices, loop_open_by, still_exact};
use jkbase_substrate::{FenceToken, Lease, SubstrateError};
use std::fs::File;
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::task::spawn_blocking;
use tracing::{info, warn};

/// How long the job waits for one call. What takes longer goes on without it, and until that is over
/// its snapshot is in the way of the next.
const LOOK_LIMIT: Duration = Duration::from_secs(30);
/// Allocating the area and binding a loop can each take a minute on a busy disk.
const FREEZE_LIMIT: Duration = Duration::from_secs(4 * 60);
const END_LIMIT: Duration = Duration::from_secs(90);
/// The guest's flush only adds data that nobody asked to have made safe.
const SYNC: Duration = Duration::from_secs(3);
/// For whoever has the VM: a sleep, a boot, a deploy.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(100);
/// Whether a disk is unchanged is worth less: if nobody can say, it is copied.
const ASK_LOCK_WAIT: Duration = Duration::from_secs(2);
/// How long a running app's pages are written down ahead of its pause, holding its lock.
const PUSH_WAIT: Duration = Duration::from_secs(5);
/// How long the end of a snapshot is tried here, before it is left to the sweeper alone.
const CLEAR_WAIT: Duration = Duration::from_secs(60);
const CLEAR_POLL: Duration = Duration::from_millis(50);
/// Each try may pause the app.
const CLEAR_SLOWEST: Duration = Duration::from_secs(8);

/// Have `offsite` copy this server's disks: mail VMs' if it has any place for them, and apps' if the
/// config offers that. Whether owners may turn the latter on.
/// Called once the VMs of the server before are adopted and what it left of copies is known.
pub(crate) async fn serve(offsite: Option<&Offsite>, platform: &Arc<Mutex<PlatformState>>) -> bool {
    let Some(offsite) = offsite else {
        return false;
    };
    let copier = DiskCopier::of(platform).await;
    let has_mail = copier.as_ref().is_some_and(DiskCopier::has_mail);
    if !offsite.offers_disks() && !has_mail {
        return false;
    }
    let Some(copier) = copier else {
        warn!(
            "disk backups are offered in the backup config, but this server's disks can't be copied"
        );
        return false;
    };
    let offered = offsite.serve_disks(Arc::new(copier));
    info!(offered, mail = has_mail, "off-host backups of data disks");
    offered
}

/// Somebody else has the disk, or may have.
#[derive(Debug)]
struct InUse(&'static str);

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InUse {}

/// Cloning shares it.
#[derive(Clone)]
pub(crate) struct DiskCopier {
    platform: Arc<Mutex<PlatformState>>,
    /// One for each set of disks.
    sites: Vec<Site>,
    writing: Writing,
    data_dir: PathBuf,
    runtime: Handle,
}

/// A disk as it was at one moment, and the devices that show it. No share in them: a boot that ends the
/// copy would find loop B kept.
struct Taken {
    image: File,
    view: File,
    asleep: Option<Stamp>,
    devices: Weak<CopyDevices>,
}

impl DiskCopier {
    /// To be called on the main runtime. `None` if this server's disks can't be copied.
    pub(crate) async fn of(platform: &Arc<Mutex<PlatformState>>) -> Option<Self> {
        let sites = Site::all(platform).await;
        if sites.is_empty() {
            return None;
        }
        let plat = platform.lock().await;
        Some(Self {
            platform: platform.clone(),
            sites,
            writing: plat.sleeps.writing.clone(),
            data_dir: plat.data_dir.clone(),
            runtime: Handle::current(),
        })
    }

    fn has_mail(&self) -> bool {
        let any = vm_id("any", VmRole::Mail);
        self.sites.iter().any(|s| s.copies.place().is_of(&any))
    }

    /// The one `id`'s disk belongs to. If to none, any: it has no such disk, and makes no copy of it.
    fn site(&self, id: &str) -> &Site {
        let own = self.sites.iter().find(|s| s.copies.place().is_of(id));
        own.unwrap_or(&self.sites[0])
    }

    fn copies(&self, id: &str) -> &Copies {
        &self.site(id).copies
    }

    /// `look`, which blocks, on the main runtime.
    fn look<T: Send + 'static>(
        &self,
        look: impl FnOnce(&Self) -> Result<T> + Send + 'static,
    ) -> BoxFuture<'static, Result<T>> {
        let this = self.clone();
        let task = async move { spawn_blocking(move || look(&this)).await? };
        Box::pin(on_main(&self.runtime, LOOK_LIMIT, task))
    }

    fn look_at_disk(&self, pid: &str) -> Result<Option<Disk>> {
        let root = vm_paths::root(&self.data_dir, split_vm_id(pid).1);
        let Some(allocated) = app_disk_bytes(&root, pid)? else {
            return Ok(None);
        };
        let len = match std::fs::metadata(self.copies(pid).img(pid)) {
            Ok(md) => md.len(),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let place = self.copies(pid).place();
        Ok(Some(Disk {
            allocated,
            area_bytes: place.area_bytes(len),
            areas: place.areas.clone(),
        }))
    }

    /// The VM's lock, once it is free, for `wait` at most.
    async fn lock(&self, pid: &str, wait: Duration) -> Result<VmGuard> {
        let locks = self.platform.lock().await.vm_locks.clone();
        let until = Instant::now() + wait;
        loop {
            if let Some(lock) = locks.try_lock(pid) {
                return Ok(lock);
            }
            if self.is_stopping() || Instant::now() > until {
                return Err(InUse("the VM is busy").into());
            }
            tokio::time::sleep(LOCK_POLL).await;
        }
    }

    fn is_stopping(&self) -> bool {
        self.sites.iter().any(|s| s.copies.is_closed()) || LEAVING.load(Ordering::SeqCst)
    }

    async fn is_unchanged(&self, pid: String, stamp: Stamp) -> Result<bool> {
        let Ok(lock) = self.lock(&pid, ASK_LOCK_WAIT).await else {
            return Ok(false);
        };
        let this = self.clone();
        spawn_blocking(move || {
            let plat = this.platform.blocking_lock();
            let may_write = has_vm(&plat, lock.id());
            drop(plat);
            if may_write {
                return Ok(false);
            }
            let same = match std::fs::metadata(this.copies(lock.id()).img(lock.id())) {
                Ok(md) => Stamp::of(&md) == stamp,
                Err(e) if e.kind() == ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            // Whoever still has a loop may have written what hasn't reached the image.
            Ok(same && !this.copies(lock.id()).has_loop(lock.id())?)
        })
        .await?
    }

    async fn freeze_disk(&self, pid: &str) -> Result<Frozen, NotFrozen> {
        match self.try_freeze(pid).await {
            Ok(frozen) => Ok(frozen),
            // Deleted meanwhile, or there never was one: whatever failed, it did for that.
            Err(_) if matches!(self.copies(pid).img(pid).try_exists(), Ok(false)) => {
                Err(NotFrozen::NoDisk)
            }
            Err(e) => Err(why_not(e, self.is_stopping())),
        }
    }

    async fn try_freeze(&self, pid: &str) -> Result<Frozen> {
        refuse_jailed(split_vm_id(pid).1 == VmRole::Mail)?;
        let agent = self.agent_of(pid).await?;
        let (copies, id) = (self.copies(pid).clone(), pid.to_string());
        let at_work = spawn_blocking(move || copies.prepare(&id)).await??;
        let taken = async {
            if let Some(ip) = agent {
                sync_agent(&ip, SYNC).await;
            }
            let lock = self.lock(pid, LOCK_WAIT).await?;
            let this = self.clone();
            // The thread owns the lock: it is held until the VM runs again, whoever waits for that.
            spawn_blocking(move || this.take(&lock)).await?
        };
        let e = match taken.await {
            Ok(taken) => return Ok(self.hold(pid, at_work, taken)),
            Err(e) => e,
        };
        Err(match self.clear(pid, at_work).await {
            Ok(()) => e,
            Err(left) => e.context(format!("and its devices stay for now: {left:#}")),
        })
    }

    /// Where the agent of `pid`'s VM is, if that runs. An error if this VM isn't to be copied at all.
    async fn agent_of(&self, pid: &str) -> Result<Option<String>> {
        let plat = self.platform.lock().await;
        let Some(vm) = plat.vms.get(pid) else {
            return Ok(None);
        };
        refuse_jailed(vm.is_jailed())?;
        let alloc = plat.store.get_vm_allocation(pid)?;
        Ok(alloc.map(|a| a.ip))
    }

    /// The moment of the copy. Blocks, and may pause the VM.
    fn take(&self, lock: &VmGuard) -> Result<Taken> {
        let id = lock.id();
        // Under the VM's lock, so that it is still so when it is used.
        let plat = self.platform.blocking_lock();
        let runtime_dir = self.site(id).runtime_dir.clone();
        if let Some(running) = Running::of(&plat, id, runtime_dir, self.runtime.clone()) {
            drop(plat);
            return self.take_running(lock, &running);
        }
        if has_vm(&plat, id) {
            return Err(InUse("its last VM may still write to it").into());
        }
        let (lease, host) = (plat.lease.clone(), plat.host_id.clone());
        drop(plat);
        let copies = self.copies(id);
        leased(
            (&self.runtime, lease.as_ref()),
            (id, &host),
            |token| copies.keep(id, token),
            || self.take_asleep(id),
        )
    }

    fn take_running(&self, lock: &VmGuard, r: &Running) -> Result<Taken> {
        let (id, img) = (lock.id(), self.copies(lock.id()).img(lock.id()));
        refuse_jailed(r.drive.is_jailed())?;
        let from = loop_open_by(r.fc.pid, &img)?.context("the VM is on no loop of its disk")?;
        let devices = self.copies(id).build(id)?;
        let d = devices.upgrade().ok_or(SubstrateError::CopyGaveWay)?;
        let vm = Vm {
            api: &r.api,
            drive_id: "data",
            drive: &r.drive,
            records: &r.records,
            held: &r.held,
            doubt: doubt(r.fc.pid, r.fc.starttime).until(Instant::now() + PUSH_WAIT),
            budget: pause::BUDGET,
            at: &|_| {},
        };
        let moved = there(lock, &d, &from, &vm);
        if moved.on == On::Lost {
            not_left_paused(id, r);
        }
        if let Some(e) = moved.error {
            return Err(e.context("moving the app to the copy's device"));
        }
        let ms = moved.pause.unwrap_or_default().as_millis();
        info!(project = %id, ms, "paused an app to copy its disk");
        Ok(Taken {
            image: File::open(&img)?,
            view: d.open_frozen()?,
            asleep: None,
            devices,
        })
    }

    /// Nobody has the disk, so there is no pause. The caller holds its lease.
    fn take_asleep(&self, id: &str) -> Result<Taken> {
        let image = File::open(self.copies(id).img(id))?;
        // Before the look at who else is on the image: a write in between makes the disk a changed one,
        // never an unchanged one.
        let stamp = Stamp::of(&image.metadata()?);
        let devices = self.copies(id).build(id)?;
        let d = devices.upgrade().ok_or(SubstrateError::CopyGaveWay)?;
        d.freeze_asleep()?;
        Ok(Taken {
            image,
            view: d.open_frozen()?,
            asleep: Some(stamp),
            devices,
        })
    }

    fn hold(&self, pid: &str, at_work: AtWork, taken: Taken) -> Frozen {
        let devices = taken.devices;
        let (this, id) = (self.clone(), pid.to_string());
        Frozen {
            image: taken.image,
            view: taken.view,
            asleep: taken.asleep,
            hold: Box::new(Holding::new(
                &self.runtime,
                pid,
                move || Ok(still_exact(&devices)?),
                async move { this.clear(&id, at_work).await },
            )),
        }
    }

    /// End whatever there is of `pid`'s copy: the app is back on a plain loop and nothing is left. An
    /// error after [`CLEAR_WAIT`]: the sweeper goes on alone.
    async fn clear(&self, pid: &str, at_work: AtWork) -> Result<()> {
        // A preparation that got no further needs no lock to go.
        self.copies(pid).done(pid, at_work);
        let until = Instant::now() + CLEAR_WAIT;
        let mut wait = CLEAR_POLL;
        loop {
            let e = match self.sweep(pid).await {
                Ok(true) => return Ok(()),
                Ok(false) => anyhow!("something is left of it"),
                Err(e) => e,
            };
            if Instant::now() + wait > until {
                return Err(e);
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(CLEAR_SLOWEST);
        }
    }

    /// One try. Whether nothing is left.
    async fn sweep(&self, pid: &str) -> Result<bool> {
        let is_clear = async || {
            let (copies, id) = (self.copies(pid).clone(), pid.to_string());
            anyhow::Ok(spawn_blocking(move || copies.is_clear(&id)).await??)
        };
        // A boot, a deploy or the sweeper may have been first.
        if is_clear().await? {
            return Ok(true);
        }
        sweep_disk(&self.platform, self.site(pid), pid).await?;
        is_clear().await
    }
}

/// Whether a VM of this server has the disk or, not proven dead, may have it.
fn has_vm(plat: &PlatformState, id: &str) -> bool {
    plat.vms.contains_key(id)
        || plat.disk_tokens.contains_key(id)
        || plat.fc_stopping.contains_key(id)
}

/// Until the copies of such a disk have passed on a host with real VMs, none is made.
fn refuse_jailed(jailed: bool) -> Result<()> {
    if jailed {
        bail!("the disk of a jailed VM isn't copied");
    }
    Ok(())
}

fn why_not(e: anyhow::Error, stopping: bool) -> NotFrozen {
    if stopping {
        return NotFrozen::Stopping;
    }
    if e.is::<InUse>() {
        return NotFrozen::InUse(e);
    }
    match e.downcast_ref() {
        Some(SubstrateError::LoopHeld { .. }) => NotFrozen::Briefly(e),
        // It gave way to a boot or a deploy, over again before our turn at the lock.
        Some(SubstrateError::LeaseHeld { .. } | SubstrateError::CopyGaveWay) => NotFrozen::InUse(e),
        _ => NotFrozen::Failed(e),
    }
}

/// `work` on a disk no VM has, holding its lease, which `keep` leaves with the copy if that goes on. In
/// any other case, a panic too, it is released: a boot would find it held.
fn leased<T>(
    (runtime, lease): (&Handle, &dyn Lease),
    (id, host): (&str, &str),
    keep: impl FnOnce(FenceToken) -> Option<FenceToken>,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let token = runtime.block_on(lease.acquire(id, host, DISK_LEASE_TTL))?;
    let done = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| bail!("it panicked"));
    let given_back = match &done {
        Ok(_) => keep(token),
        Err(_) => Some(token),
    };
    let Some(token) = given_back else {
        return done;
    };
    runtime.block_on(lease.release(&token))?;
    done.and_then(|_| bail!("the copy gave way"))
}

impl Devices for DiskCopier {
    fn disk<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Option<Disk>>> {
        let pid = pid.to_string();
        self.look(move |c| c.look_at_disk(&pid))
    }

    fn unchanged<'a>(&'a self, pid: &'a str, stamp: Stamp) -> BoxFuture<'a, Result<bool>> {
        let (this, pid) = (self.clone(), pid.to_string());
        let ask = async move { this.is_unchanged(pid, stamp).await };
        Box::pin(on_main(&self.runtime, LOOK_LIMIT, ask))
    }

    fn occupied(&self) -> BoxFuture<'_, Result<Option<String>>> {
        // One snapshot at a time on the host, whosever disk it is of.
        self.look(|c| {
            for site in &c.sites {
                if let Some(id) = site.copies.place().with_area()? {
                    return Ok(Some(id));
                }
            }
            Ok(None)
        })
    }

    fn freeze<'a>(&'a self, pid: &'a str) -> BoxFuture<'a, Result<Frozen, NotFrozen>> {
        let (this, pid) = (self.clone(), pid.to_string());
        let freeze = async move { Ok(this.freeze_disk(&pid).await) };
        let frozen = on_main(&self.runtime, FREEZE_LIMIT, freeze);
        Box::pin(async { frozen.await.unwrap_or_else(|e| Err(NotFrozen::Failed(e))) })
    }

    fn memory_snapshot(&self, pid: &str) -> Option<Whose> {
        let now = self.writing.now();
        match now.iter().any(|id| id == pid) {
            true => Some(Whose::Own),
            false => (!now.is_empty()).then_some(Whose::Others),
        }
    }
}

#[cfg(test)]
pub(crate) mod onbox;
#[cfg(test)]
mod tests;
