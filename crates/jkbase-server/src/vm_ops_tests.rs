//! Races of deploy, delete, database drop and visitors for one VM, and callers that hang up. A
//! process stands in for the Firecracker: killed, but not reaped by the test, it is one that won't
//! die. The deploys end at their missing `live` tree, past the old VM's end and before any TAP.

use super::*;
use crate::adoption::proc_starttime;
use crate::ha_lease::{DISK_LEASE_TTL, self_fence_project};
use crate::log_shipper::LogShipper;
use crate::wake_vm::wake_project_inner;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, SnapshotMeta, Store};
use jkbase_orch::vm::VmInstance;
use std::process::Child;
use std::time::Instant;

const SOON: Duration = Duration::from_millis(300);

/// Stands in for a Firecracker, dead only once this is dropped.
struct StandIn(Child);

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Host {
    planes: Planes,
    dir: tempfile::TempDir,
}

fn project(id: &str) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        tenant_id: None,
        current_version: Some(1),
        state: ProjectState::Active,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    }
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        for id in ["vmops-a", "vmops-b"] {
            store.create_project(&project(id)).unwrap();
        }
        let logs = dir.path().join("logs");
        let planes = Planes {
            platform: Arc::new(Mutex::new(PlatformState::for_test(dir.path(), store))),
            routing: Default::default(),
            domains: Default::default(),
            shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
        };
        Host { planes, dir }
    }

    /// A Running VM with a leased disk.
    async fn run_vm(&self, id: &str) -> StandIn {
        let child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let started = proc_starttime(child.id()).unwrap();
        let run = self.dir.path().join("run");
        let mut plat = self.planes.platform.lock().await;
        let token = plat.lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
        plat.disk_tokens.insert(id.into(), token.unwrap());
        let vm = VmInstance::adopt(id, &run, child.id(), started, None);
        plat.vms.insert(id.into(), vm);
        plat.vm_states.insert(id.into(), VmLifecycle::Running);
        plat.vm_incarnations.commit(id);
        std::fs::write(self.image(id), b"disk").unwrap();
        self.make_tree(id);
        StandIn(child)
    }

    /// The project's directory, without a `live`.
    fn make_tree(&self, id: &str) {
        std::fs::create_dir_all(self.dir.path().join("hosting").join(id)).unwrap();
    }

    fn image(&self, id: &str) -> std::path::PathBuf {
        self.dir.path().join("data-disks").join(format!("{id}.img"))
    }

    fn deploy(&self, id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        deploy(self.planes.clone(), id.into(), DeployCommit::unobserved())
    }

    fn teardown(&self, id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        teardown(self.planes.platform.clone(), id.into())
    }

    fn drop_db(&self, id: &str) -> impl Future<Output = Result<DbDropOutcome>> + Send + 'static {
        drop_dedicated_db(self.planes.platform.clone(), id.into())
    }

    async fn wake(&self, id: &str) -> Result<String> {
        let p = self.planes.clone();
        wake_project_inner(id, p.platform, p.routing, p.domains, p.shipper).await
    }

    async fn plat(&self) -> MutexGuard<'_, PlatformState> {
        let lock = self.planes.platform.lock();
        tokio::time::timeout(Duration::from_secs(1), lock)
            .await
            .expect("the platform lock is held up")
    }

    async fn state(&self, id: &str) -> Option<VmLifecycle> {
        self.plat().await.vm_states.get(id).copied()
    }

    /// Until the operation on `id` has taken the VM's handle, and so waits for its end.
    async fn stopping(&self, id: &str) {
        let asked = Instant::now();
        while self.plat().await.vms.contains_key(id) {
            assert!(asked.elapsed() < Duration::from_secs(10), "never stopped");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Until nobody works on `id`.
    async fn free(&self, id: &str) {
        let locks = vm_locks(&self.planes.platform).await;
        let free = locks.lock(id, Duration::from_secs(20)).await;
        assert!(free.is_some(), "still at work");
    }

    /// What a deploy that ended without a new VM leaves: asleep, holding nothing.
    async fn assert_settled(&self, id: &str) {
        let plat = self.plat().await;
        assert_eq!(plat.vm_states.get(id), Some(&VmLifecycle::Hibernated));
        assert!(!plat.vms.contains_key(id) && !plat.disk_tokens.contains_key(id));
        let lease = plat.lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
        plat.lease
            .release(&lease.expect("the lease is free"))
            .await
            .unwrap();
    }

    async fn assert_gone(&self, id: &str) {
        let plat = self.plat().await;
        assert!(!plat.vm_states.contains_key(id) && !plat.vms.contains_key(id));
        assert!(!plat.disk_tokens.contains_key(id));
        assert!(!self.image(id).exists(), "the disk is destroyed");
    }
}

/// Start `op`, then hang up while it is still at work.
async fn hang_up<T>(op: impl Future<Output = T>) {
    let ended = tokio::time::timeout(SOON, op).await;
    assert!(ended.is_err(), "ended before the caller hung up");
}

fn is_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<DeployRefused>().is_some()
}

#[tokio::test]
async fn a_deploy_whose_client_hangs_up_in_the_queue_still_runs() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    hang_up(h.deploy("vmops-a")).await;
    drop(held);
    h.stopping("vmops-a").await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_settled("vmops-a").await;
}

#[tokio::test]
async fn a_deploy_whose_client_hangs_up_behind_a_wake_still_runs() {
    let h = Host::new();
    h.plat()
        .await
        .vm_states
        .insert("vmops-a".into(), VmLifecycle::Waking);
    hang_up(h.deploy("vmops-a")).await;
    // The wake came up.
    let child = h.run_vm("vmops-a").await;
    h.stopping("vmops-a").await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_settled("vmops-a").await;
}

#[tokio::test]
async fn an_operation_whose_client_hangs_up_during_the_stop_still_ends() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    hang_up(h.deploy("vmops-a")).await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_settled("vmops-a").await;

    let child = h.run_vm("vmops-a").await;
    hang_up(h.teardown("vmops-a")).await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_gone("vmops-a").await;

    let child = h.run_vm("vmops-a.db").await;
    hang_up(h.drop_db("vmops-a")).await;
    drop(child);
    h.free("vmops-a.db").await;
    h.assert_gone("vmops-a.db").await;
}

/// A Firecracker that won't die holds up its own project only.
#[tokio::test]
async fn a_stuck_stop_does_not_stall_another_project() {
    for op in ["deploy", "delete", "db drop"] {
        let h = Host::new();
        let id = if op == "db drop" {
            "vmops-a.db"
        } else {
            "vmops-a"
        };
        let stuck = h.run_vm(id).await;
        let at_work = match op {
            "deploy" => tokio::spawn(h.deploy("vmops-a")),
            "delete" => tokio::spawn(h.teardown("vmops-a")),
            _ => {
                let dropped = h.drop_db("vmops-a");
                tokio::spawn(async move { dropped.await.map(|_| ()) })
            }
        };
        h.stopping(id).await;

        let mut other = h.run_vm("vmops-b").await;
        let reaper = std::thread::spawn(move || other.0.wait());
        let done = tokio::time::timeout(Duration::from_secs(5), h.deploy("vmops-b")).await;
        assert!(done.is_ok(), "{op}: the other project's deploy is held up");
        h.assert_settled("vmops-b").await;
        assert!(!at_work.is_finished(), "{op}: the VM isn't dead yet");
        reaper.join().unwrap().unwrap();
        drop(stuck);
        let _ = at_work.await.unwrap();
    }
}

/// A delete during a deploy waits for it, then removes what it left.
#[tokio::test]
async fn a_delete_waits_for_the_deploy() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let deploy = tokio::spawn(h.deploy("vmops-a"));
    h.stopping("vmops-a").await;
    let delete = tokio::spawn(h.teardown("vmops-a"));
    tokio::time::sleep(SOON).await;
    assert!(!delete.is_finished());
    assert!(h.image("vmops-a").exists(), "destroyed under a live VM");
    drop(child);
    assert!(deploy.await.unwrap().is_err());
    delete.await.unwrap().unwrap();
    h.assert_gone("vmops-a").await;
}

/// A deploy that queued behind the delete of its project is refused, whoever has the id by then.
#[tokio::test]
async fn a_deploy_queued_behind_a_delete_is_refused() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let delete = tokio::spawn(h.teardown("vmops-a"));
    h.stopping("vmops-a").await;
    let (commit, mut committed) = DeployCommit::channel();
    let deploy = deploy(h.planes.clone(), "vmops-a".into(), commit);
    let deploy = tokio::spawn(deploy);
    tokio::time::sleep(SOON).await;
    {
        let plat = h.plat().await;
        plat.store.delete_project("vmops-a").unwrap();
        plat.store.create_project(&project("vmops-a")).unwrap();
    }
    drop(child);
    delete.await.unwrap().unwrap();
    let e = deploy.await.unwrap().unwrap_err();
    assert!(is_refusal(&e), "{e:#}");
    assert!(e.to_string().contains("deleted meanwhile"), "{e:#}");
    assert!(committed.try_recv().is_err());
    h.assert_gone("vmops-a").await;
}

#[tokio::test]
async fn a_second_deploy_begins_when_the_first_has_ended() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let first = tokio::spawn(h.deploy("vmops-a"));
    h.stopping("vmops-a").await;
    let (commit, mut committed) = DeployCommit::channel();
    let second = tokio::spawn(deploy(h.planes.clone(), "vmops-a".into(), commit));
    tokio::time::sleep(SOON).await;
    assert!(committed.try_recv().is_err(), "both at once");
    drop(child);
    assert!(first.await.unwrap().is_err());
    assert!(second.await.unwrap().is_err());
    assert!(committed.try_recv().is_ok());
    h.assert_settled("vmops-a").await;
}

/// Out of patience: refused, so that the control plane undoes the swap, and the old VM runs on.
#[tokio::test(start_paused = true)]
async fn a_deploy_that_never_gets_its_turn_is_refused_untouched() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    let (commit, mut committed) = DeployCommit::channel();
    let e = deploy(h.planes.clone(), "vmops-a".into(), commit).await;
    let e = e.unwrap_err();
    assert!(is_refusal(&e), "{e:#}");
    assert!(committed.try_recv().is_err());
    assert_eq!(h.state("vmops-a").await, Some(VmLifecycle::Running));
    assert!(h.plat().await.vms.contains_key("vmops-a"));
    drop(held);
    drop(child);
}

/// The database VM of a deploy and its drop: neither touches it while the other has it.
#[tokio::test(start_paused = true)]
async fn a_db_drop_and_a_db_boot_keep_out_of_each_other() {
    let h = Host::new();
    let child = h.run_vm("vmops-a.db").await;
    let held = h.plat().await.vm_locks.try_lock("vmops-a.db");
    assert_eq!(h.drop_db("vmops-a").await.unwrap(), DbDropOutcome::Busy);
    let e = crate::db_vm::boot_db_vm("vmops-a", &h.planes.platform, None).await;
    let e = e.unwrap_err();
    assert!(!is_refusal(&e), "past the app's commit point: {e:#}");
    assert!(
        h.teardown("vmops-a").await.is_err(),
        "retried by the tombstone"
    );
    let plat = h.plat().await;
    assert!(plat.vms.contains_key("vmops-a.db"));
    assert!(plat.disk_tokens.contains_key("vmops-a.db"));
    assert!(h.image("vmops-a.db").exists());
    drop((plat, held));
    drop(child);
}

/// A failed deploy settles its database VM's state only if nobody else has that VM.
#[tokio::test]
async fn a_failed_deploy_leaves_a_db_drop_alone() {
    let h = Host::new();
    let child = h.run_vm("vmops-a.db").await;
    let dropped = tokio::spawn(h.drop_db("vmops-a"));
    h.stopping("vmops-a.db").await;
    h.make_tree("vmops-a");
    assert!(h.deploy("vmops-a").await.is_err());
    assert_eq!(h.state("vmops-a.db").await, Some(VmLifecycle::Running));
    drop(child);
    assert_eq!(dropped.await.unwrap().unwrap(), DbDropOutcome::Dropped);
    h.assert_gone("vmops-a.db").await;
}

/// The lost lease of a VM that is being stopped: the disk isn't detached under it.
#[tokio::test]
async fn a_self_fence_leaves_a_vm_that_is_being_stopped() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let token = h.plat().await.disk_tokens["vmops-a"].clone();
    let deploy = tokio::spawn(h.deploy("vmops-a"));
    h.stopping("vmops-a").await;
    self_fence_project(&h.planes.platform, "vmops-a", &token).await;
    assert!(h.plat().await.disk_tokens.contains_key("vmops-a"));
    drop(child);
    let _ = deploy.await.unwrap();
    h.assert_settled("vmops-a").await;
}

/// Visitors to a sleeping app queue behind whoever has its VM, and one of them wakes it.
#[tokio::test]
async fn visitors_take_turns_and_one_wakes_the_app() {
    let h = Host::new();
    let platform = &h.planes.platform;
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    let look = || async {
        let (mut plat, turn) = look_for_wake(platform, "vmops-a").await.unwrap();
        if turn.is_some() {
            plat.vm_states.insert("vmops-a".into(), VmLifecycle::Waking);
        }
        turn.is_some()
    };
    hang_up(look()).await;
    let (a, b, ()) = tokio::join!(look(), look(), async {
        tokio::time::sleep(SOON).await;
        assert_eq!(h.state("vmops-a").await, None);
        drop(held);
    });
    assert!(a != b, "exactly one wakes it");
    assert!(h.plat().await.vm_locks.try_lock("vmops-a").is_some());
}

/// A visitor who queued behind a delete, or asks for a database VM nobody deployed, boots nothing.
#[tokio::test]
async fn a_visitor_does_not_deploy_what_is_gone() {
    let h = Host::new();
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    let (woken, ()) = tokio::join!(h.wake("vmops-a"), async {
        tokio::time::sleep(SOON).await;
        drop(held);
    });
    assert!(woken.is_err());
    assert!(h.wake("vmops-a.db").await.is_err());
    let plat = h.plat().await;
    assert!(plat.vm_states.is_empty() && plat.wake_failures.is_empty());
    assert!(plat.vm_locks.try_lock("vmops-a").is_some());
}

/// The deploy inside a wake: no deadlock on the lock the wake already holds, and it goes on when the
/// visitor hangs up. Its failure throttles the visitors behind it.
#[tokio::test]
async fn a_wake_that_must_deploy_outlives_its_visitor() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    // A snapshot lets the project wake; without an allocation it is a deploy, which fails for want
    // of a `live`.
    let files = ["snapshot", "mem"].map(|f| h.dir.path().join(f));
    let image = h.dir.path().join("content-images/vmops-a.ext4");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    for f in files.iter().chain([&image]) {
        std::fs::write(f, b"x").unwrap();
    }
    {
        let mut plat = h.plat().await;
        let asleep = VmLifecycle::Hibernated;
        plat.vm_states.insert("vmops-a".into(), asleep);
        let meta = SnapshotMeta {
            project_id: "vmops-a".into(),
            snapshot_path: files[0].to_string_lossy().into_owned(),
            mem_file_path: files[1].to_string_lossy().into_owned(),
            created_at: 0,
            vcpu_count: 1,
            mem_size_mib: 1024,
            base_rootfs_hash: None,
            deployment_version: None,
        };
        plat.store.save_snapshot_meta(&meta).unwrap();
    }
    hang_up(h.wake("vmops-a")).await;
    assert!(!h.plat().await.vms.contains_key("vmops-a"), "not begun");
    drop(child);
    h.free("vmops-a").await;
    let plat = h.plat().await;
    assert!(!plat.vms.contains_key("vmops-a"));
    assert!(plat.wake_failures.contains_key("vmops-a"));
}
