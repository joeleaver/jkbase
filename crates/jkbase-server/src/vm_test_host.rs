//! A host without real VMs, for the tests of the operations on them. A process stands in for the
//! Firecracker: killed, but not reaped by the test, it is one that won't die.

use crate::adoption::proc_starttime;
use crate::boot::Planes;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_ops::{deploy, drop_dedicated_db, teardown, vm_locks};
use crate::wake_vm::wake_project_inner;
use anyhow::Result;
use jkbase_control::api::{DbDropOutcome, DeployCommit};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, VmAllocation};
use jkbase_orch::vm::VmInstance;
use std::process::Child;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Mutex, MutexGuard, Semaphore};

pub(crate) const SOON: Duration = Duration::from_millis(300);

/// Stands in for a Firecracker, dead only once this is dropped.
pub(crate) struct StandIn(Child);

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl StandIn {
    /// It exits as soon as it is killed, as a Firecracker does.
    pub(crate) fn dies_when_killed(mut self) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let _ = self.0.wait();
        })
    }

    pub(crate) fn killed(&mut self) -> bool {
        let asked = Instant::now();
        while asked.elapsed() < Duration::from_secs(2) {
            if self.0.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

/// A guest agent and a Firecracker API that answer, but for what is held back.
pub(crate) struct Guest {
    /// Requests whose path contains one of these wait for [`Guest::let_go`].
    held: Vec<&'static str>,
    go: Semaphore,
}

impl Guest {
    pub(crate) fn let_go(&self) {
        self.go.add_permits(1000);
    }

    async fn answer(&self, mut conn: impl AsyncRead + AsyncWrite + Unpin) {
        let mut buf = vec![0; 4096];
        let n = conn.read(&mut buf).await.unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let line = head.lines().next().unwrap_or_default();
        if self.held.iter().any(|h| line.contains(h)) {
            self.go.acquire().await.unwrap().forget();
        }
        let _ = conn
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
            .await;
        while conn.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    }
}

pub(crate) struct Host {
    pub(crate) planes: Planes,
    pub(crate) dir: tempfile::TempDir,
}

pub(crate) fn project(id: &str) -> Project {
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
    pub(crate) fn new() -> Self {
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
    pub(crate) async fn run_vm(&self, id: &str) -> StandIn {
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
        if !id.ends_with(".db") {
            let mut routes = self.planes.routing.write().await;
            routes.insert(id.into(), "192.0.2.1".into());
        }
        std::fs::write(self.image(id), b"disk").unwrap();
        self.make_tree(id);
        StandIn(child)
    }

    /// Give the VM `id` an agent and a Firecracker API.
    pub(crate) async fn guest(&self, id: &str, held: &[&'static str]) -> Arc<Guest> {
        let guest = Arc::new(Guest {
            held: held.to_vec(),
            go: Semaphore::new(0),
        });
        let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        let run = self.dir.path().join("run").join(id);
        std::fs::create_dir_all(&run).unwrap();
        let api = UnixListener::bind(run.join("firecracker.sock")).unwrap();
        let g = guest.clone();
        tokio::spawn(async move {
            loop {
                let g = g.clone();
                tokio::select! {
                    c = agent.accept() => {
                        let (c, _) = c.unwrap();
                        tokio::spawn(async move { g.answer(c).await });
                    }
                    c = api.accept() => {
                        let (c, _) = c.unwrap();
                        tokio::spawn(async move { g.answer(c).await });
                    }
                }
            }
        });
        let alloc = VmAllocation {
            project_id: id.into(),
            ip,
            tap_device: "vmops-none".into(),
            mac: "02:00:00:00:00:01".into(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since: None,
        };
        self.plat().await.store.save_vm_allocation(&alloc).unwrap();
        guest
    }

    pub(crate) async fn routed(&self, id: &str) -> bool {
        self.planes.routing.read().await.contains_key(id)
    }

    pub(crate) async fn has_snapshot(&self, id: &str) -> bool {
        let plat = self.plat().await;
        plat.store.get_snapshot_meta(id).unwrap().is_some()
    }

    /// The project's directory, without a `live`.
    pub(crate) fn make_tree(&self, id: &str) {
        std::fs::create_dir_all(self.dir.path().join("hosting").join(id)).unwrap();
    }

    pub(crate) fn image(&self, id: &str) -> std::path::PathBuf {
        self.dir.path().join("data-disks").join(format!("{id}.img"))
    }

    pub(crate) fn deploy(&self, id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        deploy(self.planes.clone(), id.into(), DeployCommit::unobserved())
    }

    pub(crate) fn teardown(&self, id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        teardown(self.planes.platform.clone(), id.into())
    }

    pub(crate) fn drop_db(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<DbDropOutcome>> + Send + 'static {
        drop_dedicated_db(self.planes.platform.clone(), id.into())
    }

    pub(crate) async fn wake(&self, id: &str) -> Result<String> {
        let p = self.planes.clone();
        wake_project_inner(id, p.platform, p.routing, p.domains, p.shipper).await
    }

    pub(crate) async fn plat(&self) -> MutexGuard<'_, PlatformState> {
        let lock = self.planes.platform.lock();
        tokio::time::timeout(Duration::from_secs(1), lock)
            .await
            .expect("the platform lock is held up")
    }

    pub(crate) async fn state(&self, id: &str) -> Option<VmLifecycle> {
        self.plat().await.vm_states.get(id).copied()
    }

    /// Until the operation on `id` has taken the VM's handle, and so waits for its end.
    pub(crate) async fn stopping(&self, id: &str) {
        let asked = Instant::now();
        while self.plat().await.vms.contains_key(id) {
            assert!(asked.elapsed() < Duration::from_secs(10), "never stopped");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Until nobody works on `id`.
    pub(crate) async fn free(&self, id: &str) {
        let locks = vm_locks(&self.planes.platform).await;
        let free = locks.lock(id, Duration::from_secs(20)).await;
        assert!(free.is_some(), "still at work");
    }

    /// What a deploy that ended without a new VM leaves: asleep, holding nothing.
    pub(crate) async fn assert_settled(&self, id: &str) {
        let plat = self.plat().await;
        assert_eq!(plat.vm_states.get(id), Some(&VmLifecycle::Hibernated));
        assert!(!plat.vms.contains_key(id) && !plat.disk_tokens.contains_key(id));
        assert!(!plat.fc_stopping.contains_key(id) && !self.routed(id).await);
        let lease = plat.lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
        plat.lease
            .release(&lease.expect("the lease is free"))
            .await
            .unwrap();
    }

    pub(crate) async fn assert_gone(&self, id: &str) {
        let plat = self.plat().await;
        assert!(!plat.vm_states.contains_key(id) && !plat.vms.contains_key(id));
        assert!(!plat.disk_tokens.contains_key(id));
        assert!(!self.image(id).exists(), "the disk is destroyed");
    }
}
