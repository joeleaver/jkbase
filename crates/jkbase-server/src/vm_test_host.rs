//! A host without real VMs, for the tests of what boots them. A script stands in for Firecracker, and
//! the test answers on its API socket and as the guest's agent, and can hold either back.

use crate::adoption::proc_starttime;
use crate::log_shipper::LogShipper;
use crate::platform::{PlatformState, VmLifecycle};
use crate::vm_identity::fc_sock_pkill_pattern;
use crate::wake::wake_project;
use jkbase_common::routing::vm_key;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, VmAllocation};
use jkbase_orch::vm::VmInstance;
use jkbase_proxy::{DomainMap, RoutingTable, WakeError};
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, UnixListener};
use tokio::sync::{Mutex, MutexGuard, Semaphore};

pub(crate) const NO_TAP: &str = "vmtest-none";

/// The first slot of each test's host, see [`Host::new`].
static SLOTS: std::sync::Mutex<Vec<VmAllocation>> = std::sync::Mutex::new(vec![]);

pub(crate) fn take_slot(vm_id: &str) -> Option<VmAllocation> {
    let slots = SLOTS.lock().unwrap();
    slots.iter().find(|s| s.project_id == vm_id).cloned()
}

/// The slots of the host of the test whose app is the first of `vm_ids`. In all but the first, where
/// the guest is, nobody answers.
pub(crate) fn slots_of(vm_ids: &[&str]) -> Option<impl Fn(u8) -> (String, String, String)> {
    let first = take_slot(crate::vm_identity::base_project_id(vm_ids[0]))?;
    Some(move |octet| match octet {
        2 => (first.tap_device.clone(), first.ip.clone(), first.mac.clone()),
        n => (format!("{NO_TAP}{n}"), format!("127.0.0.{n}"), String::new()),
    })
}

/// A guest agent and a Firecracker API that answer, but for what is held back.
pub(crate) struct Guest {
    /// Firecracker requests whose line contains this wait for [`Self::go`].
    held: &'static str,
    pub(crate) go: Semaphore,
    /// Firecracker refuses to start the guest.
    pub(crate) broken: AtomicBool,
    asked: std::sync::Mutex<Vec<String>>,
    agent: std::sync::Mutex<Option<TcpSocket>>,
}

impl Guest {
    /// Whether a request whose line contains `path` came.
    pub(crate) fn was_asked(&self, path: &str) -> bool {
        self.asked.lock().unwrap().iter().any(|l| l.contains(path))
    }

    /// The agent comes up: until then its address refuses connections.
    pub(crate) fn agent_up(self: &Arc<Self>) {
        let socket = self.agent.lock().unwrap().take().expect("not up yet");
        let agent: TcpListener = socket.listen(16).unwrap();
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
        if !self.held.is_empty() && line.contains(self.held) {
            self.go.acquire().await.unwrap().forget();
        }
        let status = match line.contains("/actions") && self.broken.load(SeqCst) {
            true => "400 Bad Request",
            false => "200 OK",
        };
        let answer = format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n");
        let _ = conn.write_all(answer.as_bytes()).await;
        while conn.read(&mut buf).await.is_ok_and(|n| n > 0) {}
    }
}

/// One deployed static app, never booted: without an allocation, as a server start leaves a sleeping
/// app whose snapshot it can't use.
pub(crate) struct Host {
    pub(crate) platform: Arc<Mutex<PlatformState>>,
    pub(crate) routing: RoutingTable,
    pub(crate) domains: DomainMap,
    pub(crate) shipper: Arc<LogShipper>,
    pub(crate) guest: Arc<Guest>,
    pub(crate) id: &'static str,
    pub(crate) ip: String,
    dir: tempfile::TempDir,
}

impl Host {
    /// `id` must be the test's own: Firecrackers are killed by it, on the whole machine.
    pub(crate) fn new(id: &'static str, held: &'static str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        store
            .create_project(&Project {
                id: id.into(),
                name: id.into(),
                tenant_id: None,
                current_version: Some(1),
                state: ProjectState::Hibernated,
                vm_ip: None,
                domains: vec![],
                generation: None,
                offsite_backup: false,
            })
            .unwrap();
        let live = dir.path().join("hosting").join(id).join("live");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::write(live.join("index.html"), "hi").unwrap();

        // Waits to be killed, under a command line like the real one's.
        let fc = dir.path().join("fc");
        let script = "#!/bin/bash\necho >> \"$0.starts\"\nexec -a \"firecracker $*\" sleep 600\n";
        std::fs::write(&fc, script).unwrap();
        std::fs::set_permissions(&fc, PermissionsExt::from_mode(0o755)).unwrap();
        let mut plat = PlatformState::for_test(dir.path(), store);
        plat.firecracker_bin = fc;

        let agent = TcpSocket::new_v4().unwrap();
        agent.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        SLOTS.lock().unwrap().push(VmAllocation {
            project_id: id.into(),
            ip: ip.clone(),
            tap_device: NO_TAP.into(),
            mac: "02:00:00:00:00:01".into(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since: None,
        });
        let guest = Arc::new(Guest {
            held,
            go: Semaphore::new(0),
            broken: AtomicBool::new(false),
            asked: Default::default(),
            agent: std::sync::Mutex::new(Some(agent)),
        });
        let logs = dir.path().join("logs");
        let host = Host {
            platform: Arc::new(Mutex::new(plat)),
            routing: Default::default(),
            domains: Default::default(),
            shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
            guest,
            id,
            ip,
            dir,
        };
        host.serve_firecracker_api();
        host
    }

    fn serve_firecracker_api(&self) {
        let run = self.dir.path().join("run").join(self.id);
        std::fs::create_dir_all(&run).unwrap();
        let sock = run.join("firecracker.sock");
        let guest = self.guest.clone();
        let mut api = UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                // Whoever starts a Firecracker removes the socket, and waits for the new one's.
                if !sock.exists() && run.exists() {
                    api = UnixListener::bind(&sock).unwrap();
                }
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(10)) => {}
                    c = api.accept() => {
                        let (c, _) = c.unwrap();
                        let g = guest.clone();
                        tokio::spawn(async move { g.answer(c).await });
                    }
                }
            }
        });
    }

    /// The app's VM runs, and its deploy or wake is over, but it has no route.
    pub(crate) async fn run_unrouted(&self) {
        let slot = take_slot(self.id).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let (pid, run) = (child.id(), self.dir.path().join("run"));
        let vm = VmInstance::adopt(self.id, &run, pid, proc_starttime(pid).unwrap(), None);
        // Reaped as soon as it is killed.
        std::thread::spawn(move || child.wait());
        let mut plat = self.plat().await;
        plat.store.save_vm_allocation(&slot).unwrap();
        plat.vms.insert(self.id.into(), vm);
        plat.vm_states.insert(self.id.into(), VmLifecycle::Running);
        plat.vm_incarnations.commit(self.id);
    }

    pub(crate) fn wake(
        &self,
    ) -> impl Future<Output = Result<String, WakeError>> + Send + 'static + use<> {
        let (p, r) = (self.platform.clone(), self.routing.clone());
        let (d, s, id) = (self.domains.clone(), self.shipper.clone(), self.id);
        async move { wake_project(id, p, r, d, s).await }
    }

    /// A visitor whose request starts a wake, and who leaves as soon as `at` holds.
    pub(crate) async fn visitor_leaves(&self, what: &str, at: impl AsyncFnMut() -> bool) {
        tokio::select! {
            r = self.wake() => panic!("woken before {what}: {r:?}"),
            () = until(what, at) => {}
        }
    }

    pub(crate) async fn plat(&self) -> MutexGuard<'_, PlatformState> {
        self.platform.lock().await
    }

    pub(crate) async fn state(&self) -> Option<VmLifecycle> {
        self.plat().await.vm_states.get(self.id).copied()
    }

    pub(crate) async fn route(&self) -> Option<String> {
        self.routing.read().await.get(&vm_key(self.id)).cloned()
    }

    /// How many Firecrackers were started.
    pub(crate) fn starts(&self) -> usize {
        let starts = std::fs::read(self.dir.path().join("fc.starts"));
        starts.map_or(0, |s| s.len())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let kill = |how: [&str; 3], whom: &str| {
            let _ = std::process::Command::new(how[0])
                .args(&how[1..])
                .arg(whom)
                .status();
        };
        kill(["pkill", "-KILL", "-f"], &fc_sock_pkill_pattern(self.id));
        // The one of `run_unrouted` has no such command line.
        if let Ok(plat) = self.platform.try_lock() {
            for pid in plat.vms.values().filter_map(|vm| vm.pid()) {
                kill(["kill", "-KILL", "--"], &pid.to_string());
            }
        }
    }
}

pub(crate) async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let asked = Instant::now();
    while !done().await {
        assert!(asked.elapsed() < Duration::from_secs(20), "never: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
