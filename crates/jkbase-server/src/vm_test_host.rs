//! A host without real VMs, for the tests of the operations on them. A process stands in for the
//! Firecracker: killed, but not reaped by the test, it is one that won't die.

use crate::adoption::proc_starttime;
use crate::boot::Planes;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::routes::{drop_routes, route_of};
use crate::vm_identity::{split_vm_id, vm_size_for};
use crate::vm_lock::lock_vm;
use crate::vm_ops::{deploy, drop_dedicated_db, teardown};
use crate::wake::wake_project;
use anyhow::Result;
use jkbase_common::routing::vm_key;
use jkbase_control::api::{DbDropOutcome, DeployCommit};
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, VmAllocation};
use jkbase_orch::vm::VmInstance;
use jkbase_proxy::WakeError;
use jkbase_substrate::{Backend, BlockDevice, Caps, DataDiskProvider, Ensured, FenceToken};
use std::os::unix::fs::PermissionsExt;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, UnixListener};
use tokio::sync::{Mutex, MutexGuard, Semaphore};

pub(crate) const SOON: Duration = Duration::from_millis(300);
pub(crate) const NO_TAP: &str = "vmops-none";

/// The first slot of each test's host, which its app's VM gets, see [`Host::unallocate`].
static SLOTS: std::sync::Mutex<Vec<VmAllocation>> = std::sync::Mutex::new(vec![]);

pub(crate) fn take_slot(vm_id: &str) -> Option<VmAllocation> {
    let slots = SLOTS.lock().unwrap();
    slots.iter().find(|s| s.project_id == vm_id).cloned()
}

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
        self.killed_within(Duration::from_secs(2))
    }

    /// Short is enough where nobody is at work on it any more: a kill was sent by then.
    pub(crate) fn killed_within(&mut self, wait: Duration) -> bool {
        let asked = Instant::now();
        while asked.elapsed() < wait {
            if self.0.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

/// The slots of the host of the test whose app is the first of `vm_ids`. In all but the first, where
/// the guest is, nobody answers.
pub(crate) fn slots_of(vm_ids: &[&str]) -> Option<impl Fn(u8) -> (String, String, String)> {
    let first = take_slot(crate::vm_identity::base_project_id(vm_ids[0]))?;
    Some(move |octet| match octet {
        2 => (
            first.tap_device.clone(),
            first.ip.clone(),
            first.mac.clone(),
        ),
        n => (
            format!("{NO_TAP}{n}"),
            format!("127.0.0.{n}"),
            String::new(),
        ),
    })
}

/// A guest agent and a Firecracker API that answer, but for what is held back.
pub(crate) struct Guest {
    /// Requests whose path contains one of these wait for [`Guest::let_go`].
    held: Vec<&'static str>,
    pub(crate) go: Semaphore,
    mem: u64,
    /// Firecracker refuses to start the guest.
    pub(crate) broken: AtomicBool,
    asked: std::sync::Mutex<Vec<String>>,
    /// An agent that isn't up yet: its address refuses connections.
    agent: std::sync::Mutex<Option<TcpSocket>>,
}

/// In `held`: the agent isn't up before [`Guest::agent_up`].
pub(crate) const AGENT: &str = "agent";

impl Guest {
    /// Whether a request whose line contains `path` came.
    pub(crate) fn was_asked(&self, path: &str) -> bool {
        self.asked.lock().unwrap().iter().any(|l| l.contains(path))
    }

    pub(crate) fn let_go(&self) {
        self.go.add_permits(1000);
    }

    pub(crate) fn agent_up(self: &Arc<Self>) {
        let socket = self.agent.lock().unwrap().take().expect("not up yet");
        let agent: TcpListener = socket.listen(1024).unwrap();
        let g = self.clone();
        tokio::spawn(async move {
            while let Ok((conn, _)) = agent.accept().await {
                let g = g.clone();
                tokio::spawn(async move { g.answer(conn).await });
            }
        });
    }

    async fn answer(&self, mut conn: impl AsyncRead + AsyncWrite + Unpin) {
        let mut buf = vec![0; 4096];
        let n = conn.read(&mut buf).await.unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let line = head.lines().next().unwrap_or_default();
        self.asked.lock().unwrap().push(line.to_string());
        if self.held.iter().any(|h| line.contains(h)) {
            self.go.acquire().await.unwrap().forget();
        }
        let status = match line.contains("/actions") && self.broken.load(SeqCst) {
            true => "400 Bad Request",
            false => "200 OK",
        };
        if line.contains("/snapshot/create") {
            write_snapshot(&head, self.mem);
        }
        let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
        let _ = conn.write_all(answer.as_bytes()).await;
        while conn.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    }
}

/// The memory of a guest `id`, in bytes.
pub(crate) fn guest_mem(id: &str) -> u64 {
    u64::from(vm_size_for(split_vm_id(id).1).mem_size_mib) << 20
}

/// The files that `asked` names, as Firecracker leaves them: an empty one is no snapshot, and on the
/// disk the memory is as long as the guest's. What goes into RAM is read, so there it is a byte.
fn write_snapshot(asked: &str, guest_mem: u64) {
    let (_, body) = asked.split_once("\r\n\r\n").unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    for file in ["snapshot_path", "mem_file_path"] {
        let path = body[file].as_str().unwrap();
        std::fs::write(path, b"s").unwrap();
        if file == "mem_file_path" && !path.starts_with("/proc/") {
            let mem = std::fs::File::options().write(true).open(path).unwrap();
            mem.set_len(guest_mem).unwrap();
        }
    }
}

/// In `held`: the disk's attach waits for [`Disk::go`].
pub(crate) const ATTACH: &str = "attach";

/// A data disk without a loop device.
pub(crate) struct Disk {
    pub(crate) go: Semaphore,
    pub(crate) attaching: AtomicBool,
    /// The next boot panics at it.
    pub(crate) panics: AtomicBool,
    /// Nobody gets it detached while the test holds this.
    pub(crate) stays: Mutex<()>,
}

impl Backend for Disk {
    fn backend_name(&self) -> &str {
        "test"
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
        assert!(!self.panics.swap(false, SeqCst), "the test's panic");
        Ok(true)
    }
    async fn attach_rwo(&self, _: &str, _: &FenceToken) -> jkbase_substrate::Result<BlockDevice> {
        self.attaching.store(true, SeqCst);
        self.go.acquire().await.unwrap().forget();
        Ok(BlockDevice {
            path: "/dev/null".into(),
        })
    }
    async fn detach(&self, _: &str) -> jkbase_substrate::Result<()> {
        let _gone = self.stays.lock().await;
        Ok(())
    }
    async fn destroy(&self, _: &str) -> jkbase_substrate::Result<()> {
        Ok(())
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

    /// A Running VM with a leased disk. Its deploys fail, see [`Host::unbootable`].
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
        plat.sleeps.earlier_in_test = Some(false);
        plat.vm_states.insert(id.into(), VmLifecycle::Running);
        plat.vm_incarnations.commit(id);
        if !id.ends_with(".db") {
            let mut routes = self.planes.routing.write().await;
            let ip = if id == "vmops-b" { 2 } else { 1 };
            for key in [id.to_string(), vm_key(id)] {
                routes.insert(key, format!("192.0.2.{ip}"));
            }
        }
        std::fs::write(self.image(id), b"disk").unwrap();
        drop(plat);
        self.unbootable(id).await;
        StandIn(child)
    }

    /// Give the VM `id` an agent and a Firecracker API.
    pub(crate) async fn guest(&self, id: &str, held: &[&'static str]) -> Arc<Guest> {
        let agent = TcpSocket::new_v4().unwrap();
        agent.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        let guest = Arc::new(Guest {
            held: held.to_vec(),
            go: Semaphore::new(0),
            mem: guest_mem(id),
            broken: AtomicBool::new(false),
            asked: Default::default(),
            agent: std::sync::Mutex::new(Some(agent)),
        });
        if !held.contains(&AGENT) {
            guest.agent_up();
        }
        let run = self.dir.path().join("run").join(id);
        std::fs::create_dir_all(&run).unwrap();
        let sock = run.join("firecracker.sock");
        let mut api = UnixListener::bind(&sock).unwrap();
        let g = guest.clone();
        tokio::spawn(async move {
            loop {
                // Whoever starts a Firecracker removes the socket, and waits for the new one's.
                if !sock.exists() && run.exists() {
                    api = UnixListener::bind(&sock).unwrap();
                }
                let g = g.clone();
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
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
            tap_device: NO_TAP.into(),
            mac: "02:00:00:00:00:01".into(),
            host_id: "test-host".into(),
            placement_epoch: 0,
            held_since: None,
        };
        for key in [id.to_string(), vm_key(id)] {
            if let Some(to) = self.planes.routing.write().await.get_mut(&key) {
                to.clone_from(&alloc.ip);
            }
        }
        self.plat().await.store.save_vm_allocation(&alloc).unwrap();
        guest
    }

    pub(crate) async fn routed(&self, id: &str) -> bool {
        route_of(&self.planes.routing, id).await.is_some()
    }

    pub(crate) async fn unroute(&self, id: &str) {
        drop_routes(&self.planes.routing, id).await;
    }

    /// A visitor whose request starts a wake, and who leaves as soon as `at` holds.
    pub(crate) async fn visitor_leaves(&self, id: &str, what: &str, at: impl AsyncFnMut() -> bool) {
        tokio::select! {
            r = self.wake(id) => panic!("woken before {what}: {r:?}"),
            () = until(what, at) => {}
        }
    }

    pub(crate) async fn has_snapshot(&self, id: &str) -> bool {
        let plat = self.plat().await;
        plat.store.get_snapshot_meta(id).unwrap().is_some()
    }

    /// A deployed app that sleeps, for real wakes. Its id must be the test's own: Firecrackers are
    /// killed by it, on the whole machine.
    pub(crate) async fn sleeping(
        &self,
        id: &str,
        held: &[&'static str],
    ) -> (Arc<Guest>, Arc<Disk>) {
        let base = crate::vm_identity::base_project_id(id);
        std::fs::create_dir_all(self.live(base)).unwrap();
        let guest = self.guest(id, held).await;
        let disk = Arc::new(Disk {
            go: Semaphore::new(0),
            attaching: AtomicBool::new(false),
            panics: AtomicBool::new(false),
            stays: Mutex::default(),
        });
        if !held.contains(&ATTACH) {
            disk.go.add_permits(1000);
        }
        // Waits to be killed, with the real one's arguments as its own and no child that could outlive
        // it: a pipe it holds open itself never says anything.
        let fc = self.dir.path().join("fc");
        let script = "#!/bin/bash\necho >> \"$0.starts\"\nread -rt 600 <> \"$0.pipe\"\n";
        let pipe = std::ffi::CString::new(format!("{}.pipe", fc.display())).unwrap();
        // The host's VMs share it.
        if !fc.exists() {
            // SAFETY: a valid path that outlives the call.
            assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        }
        std::fs::write(&fc, script).unwrap();
        std::fs::set_permissions(&fc, PermissionsExt::from_mode(0o755)).unwrap();
        let mut plat = self.plat().await;
        if plat.store.get_project(base).unwrap().is_none() {
            plat.store.create_project(&project(base)).unwrap();
        }
        plat.firecracker_bin = fc;
        // What stands in for a Firecracker starts only this way.
        plat.earlier_launch = true;
        plat.sleeps.earlier_in_test = Some(false);
        plat.data_disk = disk.clone();
        plat.vm_states.insert(id.into(), VmLifecycle::Hibernated);
        (guest, disk)
    }

    /// Free the VM's slot, as a server start does: its next wake is a deploy, which gets the slot again.
    pub(crate) async fn unallocate(&self, id: &str) {
        let store = &self.plat().await.store;
        let slot = store.get_vm_allocation(id).unwrap().unwrap();
        store.remove_vm_allocation(id).unwrap();
        let mut slots = SLOTS.lock().unwrap();
        slots.retain(|s| s.project_id != id);
        slots.push(slot);
    }

    /// How many Firecrackers were started.
    pub(crate) fn starts(&self) -> usize {
        let starts = std::fs::read(self.dir.path().join("fc.starts"));
        starts.map_or(0, |s| s.len())
    }

    pub(crate) fn live(&self, id: &str) -> std::path::PathBuf {
        self.dir.path().join("hosting").join(id).join("live")
    }

    /// Up, as every wake leaves it: with its re-adoption record, and an app with its route.
    pub(crate) async fn assert_up(&self, id: &str) {
        let is_db = id.ends_with(".db");
        assert_eq!(self.routed(id).await, !is_db);
        assert!(self.record(id).exists());
        let plat = self.plat().await;
        assert_eq!(plat.vm_states.get(id), Some(&VmLifecycle::Running));
        assert!(plat.vms.contains_key(id) && plat.disk_tokens.contains_key(id));
    }

    pub(crate) fn record(&self, id: &str) -> std::path::PathBuf {
        let mut found = std::fs::read_dir(self.dir.path().join("run").join(id)).unwrap();
        let named = found.find_map(|e| {
            let p = e.unwrap().path();
            (p.extension()? == "json").then_some(p)
        });
        named.unwrap_or_default()
    }

    /// A deployment no image can be built of, and a slot without a TAP where nobody answers: a deploy
    /// of `id` fails past its commit point and the old VM's end.
    pub(crate) async fn unbootable(&self, id: &str) {
        make_unbootable(&self.live(id));
        let store = &self.plat().await.store;
        if store.get_vm_allocation(id).unwrap().is_none() {
            let alloc = VmAllocation {
                project_id: id.into(),
                ip: "127.0.0.1:1".into(),
                tap_device: NO_TAP.into(),
                mac: String::new(),
                host_id: "test-host".into(),
                placement_epoch: 0,
                held_since: None,
            };
            store.save_vm_allocation(&alloc).unwrap();
        }
    }

    pub(crate) fn image(&self, id: &str) -> std::path::PathBuf {
        self.dir.path().join("data-disks").join(format!("{id}.img"))
    }

    pub(crate) fn deploy(&self, id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        deploy(self.planes.clone(), id.into(), DeployCommit::unobserved())
    }

    pub(crate) fn teardown(&self, id: &str) -> impl Future<Output = Result<()>> + Send + 'static {
        teardown(self.planes.clone(), id.into())
    }

    pub(crate) fn drop_db(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<DbDropOutcome>> + Send + 'static {
        drop_dedicated_db(self.planes.platform.clone(), id.into())
    }

    pub(crate) fn wake(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<String, WakeError>> + Send + 'static {
        let (p, id) = (self.planes.clone(), id.to_string());
        async move { wake_project(&id, p.platform, p.routing, p.domains, p.shipper).await }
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
        let free = lock_vm(&self.planes.platform, id, Duration::from_secs(20)).await;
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

impl Drop for Host {
    fn drop(&mut self) {
        if let Ok(plat) = self.planes.platform.try_lock() {
            for fc in plat.vms.values().filter_map(VmInstance::process) {
                fc.kill();
            }
        }
    }
}

/// Make `live` a deployment whose server's manifest can't be read.
pub(crate) fn make_unbootable(live: &std::path::Path) {
    std::fs::create_dir_all(live.join("_servers")).unwrap();
    std::fs::write(live.join("_servers/web.json"), b"{").unwrap();
}

/// Let `by` pass at once, in a wait that nothing real would end sooner. What does begin meanwhile (a
/// process to wait for, say) has at most `by` less for it: the clock is the real one again after this, so
/// stop a little short of the limit a test is about.
pub(crate) async fn skip(by: Duration) {
    tokio::time::pause();
    tokio::time::sleep(by).await;
    tokio::time::resume();
}

pub(crate) async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let asked = Instant::now();
    while !done().await {
        assert!(asked.elapsed() < Duration::from_secs(20), "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
