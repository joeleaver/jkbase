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
use crate::disk_health::moved::Known;
use crate::disk_health::mover::{Baseline, Mover, NoBaseline};
use crate::disk_moves::{LEAVING, On, Vm, doubt, there};
use crate::disk_recovery::Site;
use crate::disk_sweep::{Running, not_left_paused, sweep_disk};
use crate::ha_lease::DISK_LEASE_TTL;
use crate::mail_vm::restore_mark;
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
use jkbase_control::store::{MailboxPlane, Store};
use jkbase_orch::pause;
use jkbase_orch::vm::FcProcess;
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
/// A mail VM that hangs is asked for a minute and a half before.
const FREEZE_LIMIT: Duration = Duration::from_secs(6 * 60);
const END_LIMIT: Duration = Duration::from_secs(90);
/// For an agent that isn't asked about its disk, or can't say. The guest's flush only adds data that
/// nobody asked to have made safe.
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
    mover: Mover,
}

/// A disk as it was at one moment, and the devices that show it. No share in them: a boot that ends the
/// copy would find loop B kept.
struct Taken {
    image: File,
    view: File,
    asleep: Option<Stamp>,
    devices: Weak<CopyDevices>,
    /// The VM that was moved, and how it was before.
    moved: Option<(FcProcess, Baseline)>,
}

impl DiskCopier {
    /// To be called on the main runtime. `None` if this server's disks can't be copied.
    pub(crate) async fn of(platform: &Arc<Mutex<PlatformState>>) -> Option<Self> {
        let sites = Site::all(platform).await;
        if sites.is_empty() {
            return None;
        }
        let mover = Mover::of(platform).await;
        let plat = platform.lock().await;
        Some(Self {
            platform: platform.clone(),
            sites,
            writing: plat.sleeps.writing.clone(),
            data_dir: plat.data_dir.clone(),
            runtime: Handle::current(),
            mover,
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
        let (this, id) = (self.clone(), pid.to_string());
        let at_work = spawn_blocking(move || {
            // Before any device is made. It is asked again under the VM's lock.
            let fc = this
                .platform
                .blocking_lock()
                .vms
                .get(&id)
                .map(|vm| vm.process());
            if let Some(Some(fc)) = fc {
                this.mover.moves().may_move(&fc)?;
            }
            anyhow::Ok(this.copies(&id).prepare(&id)?)
        });
        let at_work = at_work.await??;
        let e = match self.take_in_turn(pid).await {
            Ok(taken) => return Ok(self.hold(pid, at_work, taken)),
            Err(e) => e,
        };
        Err(match self.clear(pid, at_work).await {
            Ok(()) => e,
            Err(left) => e.context(format!("and its devices stay for now: {left:#}")),
        })
    }

    /// Ask the guest, then take the VM's lock; again if it is another VM by then. The guest isn't asked
    /// under the lock: whoever wants the VM would wait for it.
    async fn take_in_turn(&self, pid: &str) -> Result<Taken> {
        let until = Instant::now() + LOCK_WAIT;
        loop {
            let before = self.before_the_move(pid, until).await?;
            let lock = self.lock(pid, LOCK_WAIT).await?;
            let this = self.clone();
            // The thread owns the lock: it is held until the VM runs again, whoever waits for that.
            let taken = spawn_blocking(move || this.take(&lock, before)).await??;
            if let Some(taken) = taken {
                return Ok(taken);
            }
            if Instant::now() > until {
                return Err(InUse("the VM is started or stopped again and again").into());
            }
        }
    }

    /// How the VM is that is to be moved. `None` if none runs. An error: there is no move now.
    async fn before_the_move(&self, pid: &str, until: Instant) -> Result<Option<Baseline>> {
        loop {
            if !self.platform.lock().await.vms.contains_key(pid) {
                return Ok(None);
            }
            match self.mover.before(pid).await {
                Ok(before) => {
                    if matches!(before.known, Known::Unsaid | Known::CutOff)
                        && let Some(ip) = self.agent_of(pid).await?
                    {
                        sync_agent(&ip, SYNC).await;
                    }
                    return Ok(Some(before));
                }
                Err(NoBaseline::Late) => bail!("the VM's disk doesn't answer in time to move it"),
                Err(NoBaseline::Changes) if self.is_stopping() || Instant::now() > until => {
                    return Err(InUse("the VM is busy").into());
                }
                Err(NoBaseline::Changes) => tokio::time::sleep(LOCK_POLL).await,
            }
        }
    }

    /// Where the agent of `pid`'s VM is, if that runs.
    async fn agent_of(&self, pid: &str) -> Result<Option<String>> {
        let plat = self.platform.lock().await;
        if !plat.vms.contains_key(pid) {
            return Ok(None);
        }
        let alloc = plat.store.get_vm_allocation(pid)?;
        Ok(alloc.map(|a| a.ip))
    }

    /// The moment of the copy. Blocks, and may pause the VM. `None` if the VM that runs isn't the one
    /// that `before` is of.
    fn take(&self, lock: &VmGuard, before: Option<Baseline>) -> Result<Option<Taken>> {
        let id = lock.id();
        // Under the VM's lock, so that it is still so when it is used.
        let plat = self.platform.blocking_lock();
        let runtime_dir = self.site(id).runtime_dir.clone();
        if let Some(running) = Running::of(&plat, id, runtime_dir, self.runtime.clone()) {
            let incarnation = plat.vm_incarnations.current(id);
            let store = plat.store.clone();
            drop(plat);
            let Some(before) = before.filter(|b| Some(b.incarnation) == incarnation) else {
                return Ok(None);
            };
            return self.take_running(lock, &running, &store, before).map(Some);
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
        .map(Some)
    }

    fn take_running(
        &self,
        lock: &VmGuard,
        r: &Running,
        store: &Store,
        before: Baseline,
    ) -> Result<Taken> {
        let (id, img) = (lock.id(), self.copies(lock.id()).img(lock.id()));
        let moves = self.mover.moves();
        // Under the lock, so that nothing of the last move is found after this.
        moves.may_move(&r.fc)?;
        let owner = owner(store, id);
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
            is_jailed: r.drive.is_jailed(),
            at: &|_| {},
        };
        let moved = there(lock, &d, &from, &vm);
        // Also if it failed: the VM comes back from there, and is looked at then.
        if moved.on != On::Old {
            moves.moved(id, &r.fc, before.known, owner);
        }
        if moved.on == On::Lost {
            not_left_paused(id, r);
        }
        if let Some(e) = moved.error {
            return Err(e.context("moving the app to the copy's device"));
        }
        Ok(Taken {
            image: File::open(&img)?,
            view: d.open_frozen()?,
            asleep: None,
            devices,
            moved: Some((r.fc, before)),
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
            moved: None,
        })
    }

    fn hold(&self, pid: &str, at_work: AtWork, taken: Taken) -> Frozen {
        let devices = taken.devices;
        // The VM's lock is free again: an answer can be of use.
        let look = taken.moved.map(|(fc, before)| {
            let devices = devices.clone();
            let arrived = move || {
                let d = devices.upgrade().ok_or(SubstrateError::CopyGaveWay)?;
                Ok(d.was_written()?)
            };
            self.mover.after_there(pid, fc, before, arrived)
        });
        let (this, id) = (self.clone(), pid.to_string());
        Frozen {
            image: taken.image,
            view: taken.view,
            asleep: taken.asleep,
            hold: Box::new(Holding::new(
                &self.runtime,
                pid,
                move || Ok(still_exact(&devices)?),
                look,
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

/// By whom hangs after moves are counted: the tenant, or the project if it has none.
fn owner(store: &Store, id: &str) -> String {
    let project = split_vm_id(id).0;
    let found = store.get_project(project).ok().flatten();
    let tenant = found.and_then(|p| p.tenant_id);
    match tenant {
        Some(t) => format!("tenant {t}"),
        None => format!("project {project}"),
    }
}

/// Whether a VM of this server has the disk or, not proven dead, may have it.
fn has_vm(plat: &PlatformState, id: &str) -> bool {
    plat.vms.contains_key(id)
        || plat.disk_tokens.contains_key(id)
        || plat.fc_stopping.contains_key(id)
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

    fn being_restored<'a>(&'a self, plane: &'a MailboxPlane) -> BoxFuture<'a, Result<bool>> {
        let plane = plane.clone();
        self.look(move |c| restore_mark::in_between(&c.data_dir, &plane))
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
