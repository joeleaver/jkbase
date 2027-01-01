//! While a VM, of whatever role, can't be proven dead, nothing it may still write to is let go. A project
//! id no jail can have stands in for a jail that won't clear: looking for it is an error.

use super::*;
use crate::data_disk::fence_data_disk;
use crate::platform::VmLifecycle;
use crate::self_fence::self_fence_project;
use crate::teardown::force_stop_and_cleanup;
use crate::vm_end::{CUT_OFF, clear_earlier};
use crate::vm_launch::Launcher;
use crate::vm_lock::VmGuard;
use crate::wake::wake_project;
use jkbase_orch::vm::VmInstance;
use jkbase_substrate::{
    Backend, BlockDevice, Caps, DataDiskProvider, Ensured, FenceToken, SubstrateError,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

const UNPROVEN: &str = "odd_name.mail";
const UNPROVEN_APP: &str = "odd_name";
const UNPROVEN_DB: &str = "odd_name.db";
const GONE: &str = "never-ran.mail";
const APP: &str = "mbx-unproven-app";

/// Counts what is asked of it; every disk is another's.
#[derive(Default)]
pub(crate) struct Disk {
    attached: AtomicU32,
    detached: AtomicU32,
    /// How long a detach takes, in seconds.
    pub(super) slow: AtomicU32,
    /// The disks whose loop is pinned.
    pub(crate) pinned: std::sync::Mutex<HashSet<String>>,
    /// How long closing a pin takes, in milliseconds.
    pub(crate) pages: AtomicU32,
    /// How often one was begun, its time taken from `pages`.
    pub(crate) closing: AtomicU32,
    /// After that time it isn't closed either.
    pub(crate) stuck: AtomicBool,
}

impl Disk {
    pub(crate) fn detached(&self) -> u32 {
        self.detached.load(Ordering::SeqCst)
    }
}

impl Backend for Disk {
    fn backend_name(&self) -> &str {
        "counted"
    }
    fn caps(&self) -> Caps {
        Caps::NODE_LOCAL_RWO
    }
}

#[async_trait::async_trait]
impl DataDiskProvider for Disk {
    async fn ensure(&self, _: &str, _: u64) -> jkbase_substrate::Result<Ensured> {
        Ok(Ensured::Unchanged)
    }
    async fn exists(&self, _: &str) -> jkbase_substrate::Result<bool> {
        Ok(true)
    }
    async fn attach_rwo(&self, id: &str, _: &FenceToken) -> jkbase_substrate::Result<BlockDevice> {
        self.attached.fetch_add(1, Ordering::SeqCst);
        Err(SubstrateError::DiskInUse {
            scope: id.into(),
            by: "another".into(),
            waited: std::time::Duration::ZERO,
        })
    }
    async fn close_pin(&self, id: &str) -> jkbase_substrate::Result<()> {
        let wait = Duration::from_millis(self.pages.load(Ordering::SeqCst).into());
        self.closing.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(wait).await;
        if self.stuck.load(Ordering::SeqCst) {
            return Err(SubstrateError::DiskInUse {
                scope: id.into(),
                by: "its pages".into(),
                waited: wait,
            });
        }
        self.pinned.lock().unwrap().remove(id);
        Ok(())
    }
    async fn detach(&self, id: &str) -> jkbase_substrate::Result<()> {
        // It would write the pages, under its caller's lock.
        let pinned = self.pinned.lock().unwrap().contains(id);
        assert!(!pinned, "{id} detached with its pin");
        let slow = self.slow.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(slow.into())).await;
        self.detached.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn destroy(&self, _: &str) -> jkbase_substrate::Result<()> {
        Ok(())
    }
}

pub(super) struct Host {
    pub(super) dir: tempfile::TempDir,
    pub(super) disk: Arc<Disk>,
    pub(super) platform: Arc<Mutex<PlatformState>>,
}

/// The lock of the VM `id`. By the real clock: a paused one runs ahead of the commands an end runs.
pub(super) async fn vm_of(platform: &Mutex<PlatformState>, id: &str) -> VmGuard {
    let begun = std::time::Instant::now();
    let wait = std::time::Duration::from_millis(5);
    loop {
        if let Some(vm) = crate::vm_lock::lock_vm(platform, id, wait).await {
            return vm;
        }
        assert!(begun.elapsed().as_secs() < 45, "{id} is busy for ever");
    }
}

pub(super) fn host() -> Host {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("s.redb")).unwrap();
    let mut plat = PlatformState::for_test(dir.path(), store);
    let disk = Arc::new(Disk::default());
    plat.data_disk = disk.clone();
    Host {
        dir,
        disk,
        platform: Arc::new(Mutex::new(plat)),
    }
}

impl Host {
    /// As if `id` ran: its lease is taken and its token on record.
    pub(super) async fn holds(&self, id: &str) -> FenceToken {
        let mut plat = self.platform.lock().await;
        let host = plat.host_id.clone();
        let ttl = crate::ha_lease::DISK_LEASE_TTL;
        let token = plat.lease.acquire(id, &host, ttl).await.unwrap();
        plat.disk_tokens.insert(id.into(), token.clone());
        self.disk.pinned.lock().unwrap().insert(id.into());
        token
    }
    pub(super) async fn held(&self, id: &str) -> bool {
        self.platform.lock().await.disk_tokens.contains_key(id)
    }
    pub(super) fn detached(&self) -> u32 {
        self.disk.detached()
    }
    pub(super) async fn state(&self, id: &str) -> Option<VmLifecycle> {
        self.platform.lock().await.vm_states.get(id).copied()
    }
    /// Until nothing is in flight for `id`.
    pub(super) async fn settled(&self, id: &str) {
        let begun = std::time::Instant::now();
        while self.state(id).await == Some(VmLifecycle::Hibernating) {
            assert!(begun.elapsed().as_secs() < 45, "{id} is marked for ever");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test]
async fn a_forced_stop_keeps_the_disk() {
    let h = host();
    for id in [UNPROVEN, UNPROVEN_APP, UNPROVEN_DB] {
        h.holds(id).await;
        let vm = vm_of(&h.platform, id).await;
        force_stop_and_cleanup(&vm, &h.platform, None).await;
        assert!(h.held(id).await, "{id}");
        assert_eq!(h.detached(), 0);
    }

    for id in [GONE, APP] {
        h.holds(id).await;
        let vm = vm_of(&h.platform, id).await;
        force_stop_and_cleanup(&vm, &h.platform, None).await;
        assert!(!h.held(id).await, "{id}");
    }
    assert_eq!(h.detached(), 2);
}

/// A boot dropped halfway, as when its task panics.
#[tokio::test(start_paused = true)]
async fn a_dropped_boot_keeps_the_disk() {
    let h = host();
    let launcher = Launcher::of(&*h.platform.lock().await);
    for (id, detached) in [(UNPROVEN, 0), (UNPROVEN_APP, 0), (GONE, 1), (APP, 2)] {
        let token = h.holds(id).await;
        let (disk, lease) = {
            let plat = h.platform.lock().await;
            (plat.data_disk.clone(), plat.lease.clone())
        };
        let guard =
            crate::data_disk::DiskLeaseGuard::for_test(disk, lease, id, token, launcher.clone());
        // It detaches in a task of its own, with no lock: there the pin may be closed with it.
        h.disk.pinned.lock().unwrap().clear();
        drop(guard);
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        assert_eq!(h.detached(), detached, "{id}");
    }
}

/// A wake that can't be committed lets go of its disk only once that is written out; else the next
/// start does.
#[tokio::test]
async fn an_aborted_wake_keeps_a_disk_that_isnt_written_out() {
    for stuck in [false, true] {
        let h = host();
        let token = h.holds(GONE).await;
        h.disk.stuck.store(stuck, Ordering::SeqCst);
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let since = crate::adoption::proc_starttime(child.id()).unwrap();
        let run = h.dir.path().join("run");
        let vm = VmInstance::adopt(GONE, &run, child.id(), since, None);
        let reaper = std::thread::spawn(move || child.wait());

        let mut plat = h.platform.lock().await;
        plat.disk_tokens.clear();
        let (disk, lease) = (plat.data_disk.clone(), plat.lease.clone());
        let guard = crate::data_disk::DiskLeaseGuard::for_test(
            disk,
            lease,
            GONE,
            token,
            Launcher::of(&plat),
        );
        crate::wake_commit::abort_wake(plat, GONE, vm, Some(guard), &run).await;
        reaper.join().unwrap().unwrap();
        assert_eq!(
            (h.held(GONE).await, h.detached()),
            (stuck, u32::from(!stuck))
        );

        h.disk.stuck.store(false, Ordering::SeqCst);
        let launcher = Launcher::of(&*h.platform.lock().await);
        let lock = vm_of(&h.platform, GONE).await;
        clear_earlier(&h.platform, &launcher, &lock).await.unwrap();
        assert!(!h.held(GONE).await);
        h.holds(GONE).await; // its lease was released too
    }
}

#[tokio::test]
async fn a_lost_lease_doesnt_detach_the_disk() {
    let h = host();
    for (id, detached) in [(UNPROVEN, 0), (UNPROVEN_DB, 0), (GONE, 1), (APP, 2)] {
        let token = h.holds(id).await;
        self_fence_project(&h.platform, &Default::default(), id, &token).await;
        h.settled(id).await;
        drop(vm_of(&h.platform, id).await); // to its last step
        assert_eq!(h.detached(), detached, "{id}");
    }
}

#[tokio::test]
async fn the_next_start_lets_go_of_a_kept_disk_only_after_the_jail_is_clear() {
    let h = host();
    let launcher = Launcher::of(&*h.platform.lock().await);
    h.holds(UNPROVEN).await;
    let vm = vm_of(&h.platform, UNPROVEN).await;
    assert!(clear_earlier(&h.platform, &launcher, &vm).await.is_err());
    assert!(h.held(UNPROVEN).await);
    assert_eq!(h.detached(), 0);

    h.holds(GONE).await;
    let vm = vm_of(&h.platform, GONE).await;
    clear_earlier(&h.platform, &launcher, &vm).await.unwrap();
    assert!(!h.held(GONE).await);
    assert_eq!(h.detached(), 1);
    h.holds(GONE).await; // its lease was released too
    // One a lost lease left attached.
    h.platform.lock().await.disk_tokens.clear();
    clear_earlier(&h.platform, &launcher, &vm).await.unwrap();
    assert_eq!(h.detached(), 2);
}

/// Whichever way its end is tried, the network goes when the proof doesn't come.
#[tokio::test]
async fn one_that_may_still_run_is_cut_off() {
    let ways = [
        "stop",
        "removal",
        "forced stop",
        "lost lease",
        "next start",
        "no jails",
    ];
    for (n, way) in ways.into_iter().enumerate() {
        let h = host();
        // No TAP is called this.
        let tap = |id: &str| format!("no-{n}-{}", &id[..2]);
        for id in [UNPROVEN, GONE] {
            let slot = |o: u8| (tap(id), format!("192.0.2.{o}"), format!("m{o}"));
            let plat = h.platform.lock().await;
            plat.store.allocate_vm(id, "", &slot).unwrap();
            drop(plat);
            let project = split_vm_id(id).0;
            match way {
                "stop" => drop(stop::stop(&h.platform, project).await),
                "removal" => {
                    let vm = vm_of(&h.platform, id).await;
                    drop(end::end(&h.platform, &vm, None, end::Then::Removed).await)
                }
                "forced stop" => {
                    let vm = vm_of(&h.platform, id).await;
                    force_stop_and_cleanup(&vm, &h.platform, None).await
                }
                "lost lease" => {
                    let token = h.holds(id).await;
                    self_fence_project(&h.platform, &Default::default(), id, &token).await;
                    h.settled(id).await;
                }
                "next start" => {
                    let launcher = Launcher::of(&*h.platform.lock().await);
                    let vm = vm_of(&h.platform, id).await;
                    drop(clear_earlier(&h.platform, &launcher, &vm).await);
                }
                _ => {}
            }
        }
        if way == "no jails" {
            std::fs::create_dir_all(h.dir.path().join("mail")).unwrap();
            std::fs::write(h.dir.path().join("mail/jail"), b"no directory").unwrap();
            crate::adoption::adopt_or_reap(&h.platform, &Default::default(), &Default::default())
                .await;
        }
        let cut = CUT_OFF.lock().unwrap();
        assert!(cut.contains(&tap(UNPROVEN)), "{way}");
        // Nobody knows which of them run.
        assert_eq!(cut.contains(&tap(GONE)), way == "no jails", "{way}");
    }
}

/// Whoever has a mail disk attached is no VM of ours by then: no second try.
#[tokio::test]
async fn a_disk_in_use_isnt_taken() {
    let h = host();
    let plat = h.platform.lock().await;
    let (lease, host) = (plat.lease.clone(), plat.host_id.clone());
    let (disk, launcher) = (plat.data_disk.clone(), Launcher::of(&plat));
    assert!(
        fence_data_disk(&disk, &lease, &host, GONE, 1, &launcher)
            .await
            .is_err()
    );
    assert_eq!(h.disk.attached.load(Ordering::SeqCst), 1);
}

/// Without mailboxes there is no mail VM to start, whoever asks.
#[tokio::test]
async fn no_wake_starts_one() {
    let h = host();
    let logs = jkbase_control::logstore::LogStore::new(h.dir.path().join("logs"));
    let shipper = crate::log_shipper::LogShipper::new(logs, h.dir.path().join("cursors"));
    let woken = wake_project(
        GONE,
        h.platform.clone(),
        Default::default(),
        Default::default(),
        shipper,
    );
    let e = format!("{:?}", woken.await.unwrap_err());
    assert!(e.contains("has no mailboxes"), "{e}");
    let plat = h.platform.lock().await;
    assert!(plat.store.get_vm_allocation(GONE).unwrap().is_none());
    assert!(!plat.vm_states.contains_key(GONE));
}

#[tokio::test]
async fn one_that_doesnt_answer_isnt_snapshotted() {
    // TEST-NET-1: nobody.
    assert!(!may_snapshot(GONE, "192.0.2.1").await);
    assert!(may_snapshot("shop", "192.0.2.1").await);
}
