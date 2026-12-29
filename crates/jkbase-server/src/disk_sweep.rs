//! Removes what is left of disk copies that nobody works on: a server's that died, or one whose copier
//! gave up or panicked. An adopted VM may run on a live device until then. Comes back until it is done, as whoever has a device open may take long to go.
//!
//! In the background from a server's start on. A try holds only that app's lock, and only briefly, so
//! no boot waits for it; a boot that is first removes the same by itself (`Copies::attach`).

use crate::disk_health::mover::{Mover, owner};
use crate::disk_moves::held::Pinned;
use crate::disk_moves::records::DiskRecords;
use crate::disk_moves::{On, Vm, back, doubt};
use crate::disk_recovery::Site;
use crate::disk_sweep_jail::{JailOf, only_live, put_path_right, stay_bound};
use crate::ha_lease::DISK_LEASE_TTL;
use crate::platform::PlatformState;
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use anyhow::{Context, Result, bail};
use jkbase_orch::pause::{self, Api};
use jkbase_orch::vm::{DataDrive, FcProcess};
use jkbase_proxy::VmEnds;
use jkbase_substrate::disk_copy::{CopyDevices, has_open_still};
use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

/// Between two looks for leftovers, and between two tries at one at most.
const LOOK: Duration = Duration::from_secs(10);
const SLOWEST: Duration = Duration::from_secs(60);
/// While something is left.
const SOON: Duration = Duration::from_secs(1);
/// What is left for so long won't go by itself.
const REPORT: Duration = Duration::from_secs(3600);

pub(crate) async fn run(platform: Arc<Mutex<PlatformState>>) {
    let sites = Site::all(&platform).await.into_iter();
    let mut sweepers: Vec<_> = sites.map(|s| Sweeper::new(platform.clone(), s)).collect();
    loop {
        for s in &mut sweepers {
            s.round().await;
        }
        let Some(pause) = sweepers.iter().map(Sweeper::pause).min() else {
            return;
        };
        tokio::time::sleep(pause).await;
    }
}

/// One leftover that didn't go at the first try.
struct Stuck {
    since: Instant,
    next: Instant,
    wait: Duration,
    reported: bool,
}

pub(crate) struct Sweeper {
    platform: Arc<Mutex<PlatformState>>,
    site: Site,
    /// A try that hangs holds up no other disk's.
    tries: JoinSet<(String, Result<bool>)>,
    trying: HashSet<String>,
    stuck: HashMap<String, Stuck>,
}

impl Sweeper {
    pub(crate) fn new(platform: Arc<Mutex<PlatformState>>, site: Site) -> Self {
        Self {
            platform,
            site,
            tries: JoinSet::new(),
            trying: HashSet::new(),
            stuck: HashMap::new(),
        }
    }

    fn pause(&self) -> Duration {
        match self.trying.is_empty() && self.stuck.is_empty() {
            true => LOOK,
            false => SOON,
        }
    }

    /// Note how the tries went, and begin those that are due. Waits for none.
    pub(crate) async fn round(&mut self) {
        while let Some(done) = self.tries.try_join_next() {
            // The work's own panic is an error in here, so this has the id.
            if let Ok((id, done)) = done {
                self.trying.remove(&id);
                self.note(id, done);
            }
        }
        let copies = self.site.copies.clone();
        let left = tokio::task::spawn_blocking(move || copies.left()).await;
        let ids = match left {
            Ok(Ok(ids)) => ids,
            Ok(Err(e)) => return warn!(error = %e, "leftovers of disk copies can't be listed"),
            Err(e) => return warn!(error = %e, "leftovers of disk copies can't be listed"),
        };
        // A boot may have been first.
        self.stuck
            .retain(|id, _| ids.contains(id) || self.trying.contains(id));
        for id in ids {
            let due = self.stuck.get(&id).is_none_or(|s| s.next <= Instant::now());
            if !due || !self.trying.insert(id.clone()) {
                continue;
            }
            let (platform, site) = (self.platform.clone(), self.site.clone());
            self.tries.spawn(async move {
                let done = sweep_disk(&platform, &site, &id).await;
                (id, done)
            });
        }
    }

    /// `done` as [`sweep_disk`] says it.
    fn note(&mut self, id: String, done: Result<bool>) {
        let e = match done {
            Ok(removed) => {
                self.stuck.remove(&id);
                if removed {
                    info!(project = %id, "removed what was left of a disk copy");
                }
                return;
            }
            Err(e) => format!("{e:#}"),
        };
        let now = Instant::now();
        let stuck = self.stuck.entry(id.clone()).or_insert_with(|| {
            warn!(project = %id, error = %e, "what is left of a disk copy stays for now");
            Stuck {
                since: now,
                next: now,
                wait: SOON,
                reported: false,
            }
        });
        stuck.next = now + stuck.wait;
        stuck.wait = (stuck.wait * 2).min(SLOWEST);
        if !stuck.reported && now - stuck.since > REPORT {
            stuck.reported = true;
            error!(project = %id, error = %e, "what is left of a disk copy doesn't go: no copies of this disk");
        }
    }
}

/// The VM this server runs, which may be on the live device: what a move of it needs, for a blocking
/// thread. An adopted one is the same.
pub(crate) struct Running {
    pub fc: FcProcess,
    pub api: Api,
    pub drive: DataDrive,
    pub records: DiskRecords,
    pub held: Pinned,
    pub ends: VmEnds,
}

impl Running {
    /// To be asked under the VM's lock, and good for as long as that is held. `None` if it doesn't run.
    pub(crate) fn of(
        plat: &PlatformState,
        id: &str,
        runtime_dir: PathBuf,
        runtime: Handle,
    ) -> Option<Self> {
        let vm = plat.vms.get(id)?;
        Some(Self {
            fc: vm.process()?,
            api: vm.api(),
            drive: vm.data_drive(),
            records: DiskRecords {
                disks: plat.data_disk.clone(),
                token: plat.disk_tokens.get(id)?.clone(),
                runtime_dir,
                id: id.to_string(),
                runtime,
            },
            held: Pinned {
                copies: plat.data_disk.copies_of(id)?.clone(),
                id: id.to_string(),
            },
            ends: plat.vm_ends.clone(),
        })
    }
}

/// For the last look of somebody who has no business with a device, as udev.
const LOOK_WAIT: Duration = Duration::from_millis(200);
/// How long one try writes the app's pages down, holding the VM's lock. The next goes on from there.
const PUSH_WAIT: Duration = Duration::from_secs(2);

/// One try. A VM on the live device is moved back on to a loop first. `false` if nothing was removed: a
/// copy is at work, or a boot was first.
pub(crate) async fn sweep_disk(
    platform: &Arc<Mutex<PlatformState>>,
    site: &Site,
    id: &str,
) -> Result<bool> {
    sweep_disk_after(platform, site, id, |_| Ok(())).await
}

/// [`sweep_disk`], after `first`, which is called with the VM's lock and the platform's held and so must
/// wait for nobody. If it fails nothing else is done.
pub(crate) async fn sweep_disk_after(
    platform: &Arc<Mutex<PlatformState>>,
    site: &Site,
    id: &str,
    first: impl FnOnce(&PlatformState) -> Result<()>,
) -> Result<bool> {
    let (vms, copies) = (platform.clone(), site.copies.clone());
    let (runtime_dir, runtime) = (site.runtime_dir.clone(), Handle::current());
    let went = Arc::new(OnceLock::new());
    let note = went.clone();
    let done = leased(platform, id, first, move |lock| {
        // Under the VM's lock, so that it is still so when it is used.
        let plat = vms.blocking_lock();
        let running = Running::of(&plat, lock.id(), runtime_dir, runtime);
        let incarnation = plat.vm_incarnations.current(lock.id());
        let (launcher, store) = (Launcher::of(&plat), plat.store.clone());
        drop(plat);
        if copies.is_clear(lock.id())? {
            return Ok(false);
        }
        let Some(taken) = copies.take_over(lock.id())? else {
            return Ok(false);
        };
        let Some(d) = &taken.devices else {
            return Ok(true);
        };
        let mut jail = JailOf {
            launcher,
            live: d.node().to_path_buf(),
            running: running.as_ref(),
            copies: &copies,
            id: lock.id(),
        };
        if let Some(r) = &running {
            // Read before the pause: nothing is to come between it and a resume that is still due.
            let left_as = incarnation.map(|i| (r.fc, i, owner(&store, lock.id())));
            let left = || {
                if let Some(left_as) = &left_as {
                    let _ = note.set(left_as.clone());
                }
            };
            come_back(lock, d, r, &mut jail, &left)?;
        }
        let on = put_path_right(&mut jail)?;
        let removed = d.remove_within(LOOK_WAIT);
        if let Some(on) = on.filter(|_| d.is_removed()) {
            stay_bound(lock.id(), copies.keep_bound(lock.id(), &on));
        }
        // Whoever reads this is to know that the VM itself is back.
        removed.with_context(|| match running {
            Some(_) => "the VM is back on its own disk, and the copy's devices stay for now",
            None => "the copy's devices stay for now",
        })?;
        Ok(true)
    })
    .await;
    // Also after an error, and with the VM's lock free again. Nothing here waits for it.
    if let Some((fc, incarnation, owner)) = went.get() {
        let mover = Mover::of(platform).await;
        mover.after_back(id, *fc, *incarnation, owner.clone());
    }
    done
}

/// Do `work` holding the VM's lock and its disk's lease, so that it is no other live server's. Not to
/// be dropped: the lease would stay. `false`, and no work done, if a copy is at work.
async fn leased(
    platform: &Arc<Mutex<PlatformState>>,
    id: &str,
    first: impl FnOnce(&PlatformState) -> Result<()>,
    work: impl FnOnce(&VmGuard) -> Result<bool> + Send + 'static,
) -> Result<bool> {
    let (lock, lease, host, held, copies) = {
        let plat = platform.lock().await;
        let lock = plat.vm_locks.try_lock(id).context("the VM is busy")?;
        first(&plat)?;
        (
            lock,
            plat.lease.clone(),
            plat.host_id.clone(),
            plat.disk_tokens.contains_key(id),
            plat.data_disk.copies_of(id).cloned(),
        )
    };
    let (id, runtime) = (id.to_string(), Handle::current());
    // A lease is files, on a disk that may be slow: off the async threads, too.
    let all = tokio::task::spawn_blocking(move || {
        // The lease is that copy's, and there is nothing to sweep.
        if copies.as_ref().is_some_and(|c| c.is_at_work(&id)) {
            return Ok(false);
        }
        let token = match (held, copies.and_then(|c| c.take_lease(&id))) {
            (true, by_copy) => by_copy,
            (false, Some(by_copy)) => Some(by_copy),
            (false, None) => Some(runtime.block_on(lease.acquire(&id, &host, DISK_LEASE_TTL))?),
        };
        // The lease goes before the lock does, or a boot in between would find it held.
        let done = catch_unwind(AssertUnwindSafe(|| work(&lock)));
        if let Some(token) = token {
            runtime.block_on(lease.release(&token))?;
        }
        drop(lock);
        done.unwrap_or_else(|_| bail!("it panicked"))
    });
    all.await?
}

/// Move the VM off the live device on to loop B, if it is there. `left` is called once it has left it, or
/// may have.
fn come_back(
    lock: &VmGuard,
    d: &CopyDevices,
    r: &Running,
    jail: &mut JailOf,
    left: &dyn Fn(),
) -> Result<()> {
    // First, whatever becomes of the VM: its area is in the way of every other disk's copy. If it stays
    // only because a reader has it open, that is in nobody's way. Else `back` refuses.
    let dropped = d.drop_frozen();
    let went = off_the_live_device(lock, d, r, jail, left);
    also_the_view(went, dropped.map_err(Into::into))
}

/// How the way back went, with why the frozen view stays if it does: said only here, as no more is
/// removed after an error. After none the removal tries it again, and says so itself.
fn also_the_view(went: Result<()>, dropped: Result<()>) -> Result<()> {
    match (went, dropped) {
        (Err(e), Err(stays)) => {
            Err(e.context(format!("and the frozen view stays for now: {stays:#}")))
        }
        (went, _) => went,
    }
}

fn off_the_live_device(
    lock: &VmGuard,
    d: &CopyDevices,
    r: &Running,
    jail: &mut JailOf,
    left: &dyn Fn(),
) -> Result<()> {
    let on_it = has_open_still(r.fc.pid, r.fc.starttime, d.node());
    if !on_it.context("whether the VM is on the live device")? {
        return Ok(());
    }
    only_live(jail, d.node())?;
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
    let moved = back(lock, d, &vm);
    // Whether it went at all is all that counts here: nobody asked the guest first.
    if moved.on != On::Old {
        left();
    }
    if moved.on == On::Lost {
        not_left_paused(lock.id(), r);
    }
    match moved.error {
        None => Ok(()),
        Some(e) => Err(e.context("the way back")),
    }
}

/// How long a jailed VM that waits for its disk may take to resume before it is killed. Killed it couldn't end
/// sooner, and it would boot from the same disk.
const SLOW_VM_WAIT: Duration = Duration::from_secs(120);

/// Ask a jailed VM for as long as it is only `slow`, and an app's once.
fn resumed_in_the_end(
    is_jailed: bool,
    mut ask: impl FnMut() -> Result<()>,
    mut slow: impl FnMut() -> bool,
) -> Result<()> {
    loop {
        match ask() {
            Err(_) if is_jailed && slow() => {}
            done => return done,
        }
    }
}

/// Whether a thread of `pid` is in the kernel's uninterruptible wait, at some moment of one second: between
/// two requests it isn't.
pub(crate) fn waits_for_a_disk(pid: u32) -> bool {
    let waits = |task: std::io::Result<std::fs::DirEntry>| {
        let stat = std::fs::read_to_string(task.ok()?.path().join("stat")).ok()?;
        // The name before it may hold anything but ends at the last bracket.
        Some(stat.rsplit_once(')')?.1.trim_start().starts_with('D'))
    };
    (0..50).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        let tasks = std::fs::read_dir(format!("/proc/{pid}/task"));
        tasks.is_ok_and(|mut t| t.any(|t| waits(t) == Some(true)))
    })
}

/// After [`On::Lost`], on either way or in a pause without a move. Resuming is safe at every instant of a move. A VM that can't be is
/// killed: its app then boots anew as after any crash, which waits for its loops, so nothing written is
/// lost. Its visits end now: that boot may take the watchdog minutes.
pub(crate) fn not_left_paused(id: &str, r: &Running) {
    let begun = Instant::now();
    let slow = || begun.elapsed() < SLOW_VM_WAIT && waits_for_a_disk(r.fc.pid);
    let ask = || pause::resume_if_paused(&r.api).map(drop);
    if let Err(e) = resumed_in_the_end(r.drive.is_jailed(), ask, slow) {
        error!(project = %id, error = %format!("{e:#}"), "a VM doesn't resume after a pause of the server's: killed");
        r.fc.kill();
        r.ends.over(id);
    }
}

#[cfg(test)]
#[path = "disk_sweep_tests.rs"]
mod tests;

/// What needs no root: no device is made.
#[cfg(test)]
mod said {
    use super::*;
    use crate::vm_test_host::Host;
    use anyhow::anyhow;

    const ID: &str = "vmops-a";

    /// Its disk answers late: killed, it would boot from the same one.
    #[test]
    fn a_jailed_vm_that_is_only_slow_is_waited_for() {
        let asks = |is_jailed, ok_at: u32, slow_until: u32| {
            let n = std::cell::Cell::new(0);
            let ask = || {
                n.set(n.get() + 1);
                anyhow::ensure!(n.get() == ok_at, "no answer");
                Ok(())
            };
            (
                resumed_in_the_end(is_jailed, ask, || n.get() < slow_until).is_ok(),
                n.get(),
            )
        };
        assert_eq!(asks(true, 1, 0), (true, 1));
        assert_eq!(asks(true, 5, 99), (true, 5));
        // It hangs in something else, or for too long.
        assert_eq!(asks(true, 5, 0), (false, 1));
        assert_eq!(asks(true, 5, 3), (false, 3));
        // An app's.
        assert_eq!(asks(false, 1, 99), (true, 1));
        assert_eq!(asks(false, 5, 99), (false, 1));
        assert!(!waits_for_a_disk(u32::MAX));
    }

    /// Neither beside a copy at work nor after somebody who was first is anything removed.
    #[tokio::test]
    async fn a_sweep_that_removes_nothing_says_so() {
        let h = Host::new();
        let site = Site::of(&h.planes.platform, "app").await.unwrap();
        let sweep = async || sweep_disk(&h.planes.platform, &site, ID).await;
        let at_work = site.copies.take_over(ID).unwrap().unwrap();
        assert!(site.copies.is_at_work(ID));
        assert!(!sweep().await.unwrap());
        drop(at_work);
        assert!(!sweep().await.unwrap());
        let _busy = h.plat().await.vm_locks.try_lock(ID).unwrap();
        assert!(sweep().await.is_err());
    }

    #[tokio::test]
    async fn only_what_was_removed_is_logged_as_removed() {
        let h = Host::new();
        let site = Site::of(&h.planes.platform, "app").await.unwrap();
        let mut sweeper = Sweeper::new(h.planes.platform.clone(), site);
        let log = h.dir.path().join("log");
        let to = Arc::new(std::fs::File::create(&log).unwrap());
        let sub = tracing_subscriber::fmt().with_ansi(false).with_writer(to);
        let _logging = crate::test_log::capture(sub.finish());
        let mut said = |done| {
            sweeper.note(ID.into(), done);
            std::fs::read_to_string(&log).unwrap()
        };
        assert_eq!(said(Ok(false)), "");
        assert!(said(Err(anyhow!("the VM is busy"))).contains("stays for now"));
        assert!(!said(Ok(false)).contains("removed"));
        assert!(said(Ok(true)).contains("removed what was left"));
    }

    #[test]
    fn a_view_that_stays_is_said_with_what_stopped_the_way_back() {
        let e = |why: &'static str| Err(anyhow!(why));
        let both = also_the_view(e("no answer"), e("busy")).unwrap_err();
        let both = format!("{both:#}");
        assert!(both.contains("view stays for now: busy") && both.contains("no answer"));
        assert_eq!(
            also_the_view(e("no answer"), Ok(()))
                .unwrap_err()
                .to_string(),
            "no answer"
        );
        // The removal that follows says it.
        also_the_view(Ok(()), e("busy")).unwrap();
    }
}
