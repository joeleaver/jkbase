use super::*;
use crate::adoption::proc_starttime;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::hibernate::{Why, hibernate_project};
use crate::log_shipper::LogShipper;
use crate::teardown::handle_teardown;
use crate::vm_runtime::write_handoff_record;
use crate::wake_vm::wake_project_inner;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, VmAllocation};
use std::os::unix::fs::FileExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::task::JoinHandle;

/// What the stand-in for Firecracker makes of a snapshot.
#[derive(Clone, Copy, PartialEq)]
enum Makes {
    /// 8 MiB of memory, two bytes of them used.
    Small,
    /// More than any copy gets done in a test.
    Endless,
    Fails,
    /// Nothing: it never answers.
    Hangs,
    /// The pause fails after 11 seconds, some CPUs stopped, and so does the first resume.
    PauseFails,
}

const USED: [u64; 2] = [0, (8 << 20) - 1];

/// One app VM: a process that stands in for its Firecracker, with that one's API, and an agent.
struct Vm {
    id: &'static str,
    dir: tempfile::TempDir,
    platform: Arc<Mutex<PlatformState>>,
    routing: jkbase_proxy::RoutingTable,
    shipper: Arc<LogShipper>,
    ip: String,
    pid: u32,
    /// The API requests, in order.
    asked: Arc<std::sync::Mutex<Vec<String>>>,
}

async fn answer(
    mut conn: impl AsyncRead + AsyncWrite + Unpin,
    makes: Makes,
    asked: Arc<std::sync::Mutex<Vec<String>>>,
) {
    let mut buf = vec![0; 4096];
    let mut got = String::new();
    // Our clients send a body, if any, as JSON.
    while !(got.contains("\r\n\r\n") && (got.starts_with("GET") || got.ends_with('}'))) {
        let n = conn.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
        if got.starts_with("POST /_jkbase") {
            break;
        }
    }
    let line = got.lines().next().unwrap().replace("http://localhost", "");
    let (mut status, reply) = ("200 OK", "{}");
    let what = if got.contains("Paused") { "Paused" } else { "" };
    let nth = {
        let mut asked = asked.lock().unwrap();
        asked.push(format!("{line} {what}"));
        let states = asked.iter().filter(|l| l.starts_with("PATCH /vm "));
        states.count()
    };
    if line.starts_with("PATCH /vm ") && makes == Makes::PauseFails && nth <= 2 {
        if nth == 1 {
            tokio::time::sleep(Duration::from_secs(11)).await;
        }
        status = "400 Bad Request";
    }
    if line.contains("/snapshot/create") {
        if makes == Makes::Hangs {
            std::future::pending::<()>().await;
        }
        let body: serde_json::Value =
            serde_json::from_str(got.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let open = |name: &str| {
            let path = body[name].as_str().unwrap();
            let mut o = std::fs::OpenOptions::new();
            o.create(true).write(true).truncate(true).open(path)
        };
        if makes == Makes::Fails {
            status = "400 Bad Request";
        } else {
            open("snapshot_path")
                .unwrap()
                .write_all_at(b"s", 0)
                .unwrap();
            let mem = open("mem_file_path").unwrap();
            let len = if makes == Makes::Small {
                8 << 20
            } else {
                4 << 40
            };
            mem.set_len(len).unwrap();
            for at in USED {
                mem.write_all_at(b"m", at).unwrap();
            }
        }
    }
    let len = reply.len();
    let _ = conn
        .write_all(format!("HTTP/1.1 {status}\r\ncontent-length: {len}\r\n\r\n{reply}").as_bytes())
        .await;
    while conn.read(&mut buf).await.is_ok_and(|n| n > 0) {}
}

impl Vm {
    /// `id` must be the test's own: Firecrackers are killed by it, on the whole machine.
    async fn running(id: &'static str, makes: Makes) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        store
            .create_project(&Project {
                id: id.into(),
                name: id.into(),
                tenant_id: None,
                current_version: Some(1),
                state: ProjectState::Active,
                vm_ip: None,
                domains: vec![],
                generation: None,
                offsite_backup: false,
            })
            .unwrap();
        let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        let run = dir.path().join("run");
        std::fs::create_dir_all(run.join(id)).unwrap();
        let api = UnixListener::bind(run.join(id).join("firecracker.sock")).unwrap();
        let asked = Arc::new(std::sync::Mutex::new(vec![]));
        let log = asked.clone();
        tokio::spawn(async move {
            loop {
                let log = log.clone();
                tokio::select! {
                    c = agent.accept() => { tokio::spawn(answer(c.unwrap().0, makes, log)); }
                    c = api.accept() => { tokio::spawn(answer(c.unwrap().0, makes, log)); }
                }
            }
        });

        let mut fc = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let pid = fc.id();
        let starttime = proc_starttime(pid).unwrap();
        // Dead means gone, as nobody else reaps it.
        std::thread::spawn(move || fc.wait());

        let alloc = VmAllocation {
            project_id: id.into(),
            ip: ip.clone(),
            tap_device: "sleeps-none".into(),
            mac: "02:00:00:00:00:01".into(),
            host_id: String::new(),
            placement_epoch: 0,
            held_since: None,
        };
        store.save_vm_allocation(&alloc).unwrap();
        let hash = "c".repeat(64);
        write_handoff_record(&run, id, Some(pid), &alloc, None, None, hash, Some(1));
        let mut plat = PlatformState::for_test(dir.path(), store);
        let token = plat.lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
        plat.disk_tokens.insert(id.into(), token.unwrap());
        let vm = VmInstance::adopt(id, &run, pid, starttime, None);
        plat.vms.insert(id.into(), vm);
        plat.vm_states.insert(id.into(), VmLifecycle::Running);
        plat.vm_incarnations.commit(id);
        plat.sleeps.room_in_test = Some(true);
        let logs = dir.path().join("logs");
        let routing: jkbase_proxy::RoutingTable = Default::default();
        routing.write().await.insert(id.into(), ip.clone());
        Vm {
            id,
            platform: Arc::new(Mutex::new(plat)),
            routing,
            shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
            dir,
            ip,
            pid,
            asked,
        }
    }

    fn sleep(&self, must: bool) -> JoinHandle<Result<()>> {
        let (p, r, s) = (
            self.platform.clone(),
            self.routing.clone(),
            self.shipper.clone(),
        );
        let id = self.id;
        tokio::spawn(async move {
            let idle = Why::Idle {
                db_relays: None,
                l4_plane: None,
            };
            let why = if must { Why::MustStop } else { idle };
            hibernate_project(id, p, r, s, why).await
        })
    }

    /// Until the snapshot is on its way to the disk.
    async fn copying(&self) {
        let began = Instant::now();
        while !self.snapshots().iter().any(|d| d.join("mem").exists()) {
            assert!(began.elapsed() < Duration::from_secs(20), "no copy");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn asked_for(&self, what: &str) {
        let began = Instant::now();
        while !self
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.starts_with(what))
        {
            assert!(began.elapsed() < Duration::from_secs(20), "no {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn visit(&self) -> Result<String> {
        let (p, r, s) = (&self.platform, &self.routing, &self.shipper);
        wake_project_inner(self.id, p.clone(), r.clone(), Default::default(), s.clone()).await
    }

    fn snapshots(&self) -> Vec<std::path::PathBuf> {
        let root = self.dir.path().join("snapshots").join(self.id);
        let found = std::fs::read_dir(root).into_iter().flatten();
        found.map(|e| e.unwrap().path()).collect()
    }

    fn alive(&self) -> bool {
        proc_starttime(self.pid).is_some()
    }

    fn resumed(&self) -> bool {
        let asked = self.asked.lock().unwrap();
        let mut states = asked.iter().filter(|l| l.starts_with("PATCH /vm "));
        states.next_back().is_some_and(|l| !l.ends_with("Paused"))
    }

    async fn state(&self) -> Option<VmLifecycle> {
        self.platform.lock().await.vm_states.get(self.id).copied()
    }

    /// The same VM as before its sleep, with all that belongs to it, and no snapshot of it.
    async fn assert_goes_on(&self) {
        assert_eq!(self.state().await, Some(VmLifecycle::Running));
        assert!(self.alive() && self.resumed());
        assert_eq!(self.routing.read().await.get(self.id), Some(&self.ip));
        let plat = self.platform.lock().await;
        assert!(plat.vms.contains_key(self.id) && plat.disk_tokens.contains_key(self.id));
        assert!(plat.sleeps.going.is_empty());
        assert!(plat.store.get_snapshot_meta(self.id).unwrap().is_none());
        let record = handoff::read_strict(&self.dir.path().join("run"), self.id);
        assert_eq!(record.expect("re-adoptable").fc_pid, self.pid);
        drop(plat);
        let began = Instant::now();
        while !self.snapshots().is_empty() {
            assert!(began.elapsed() < Duration::from_secs(5), "a snapshot left");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn assert_stopped(&self) {
        assert_eq!(self.state().await, Some(VmLifecycle::Hibernated));
        assert!(!self.alive());
        let plat = self.platform.lock().await;
        assert!(!plat.vms.contains_key(self.id) && !plat.disk_tokens.contains_key(self.id));
        assert!(!self.routing.read().await.contains_key(self.id));
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let mut kill = std::process::Command::new("kill");
        let _ = kill.arg("-KILL").arg(self.pid.to_string()).status();
    }
}

const SOON: Duration = Duration::from_secs(8);

/// However slow the disk, a visitor has the app back at once, as it was.
#[tokio::test]
async fn a_visitor_ends_a_slow_sleep() {
    let vm = Vm::running("sleeps-visit", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    let ip = timeout(SOON, vm.visit()).await.expect("at once").unwrap();
    assert_eq!(ip, vm.ip);
    sleep.await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

#[tokio::test]
async fn an_undisturbed_sleep_leaves_a_whole_snapshot_and_no_vm() {
    let vm = Vm::running("sleeps-whole", Makes::Small).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
    let plat = vm.platform.lock().await;
    assert!(plat.sleeps.going.is_empty());
    let meta = plat.store.get_snapshot_meta(vm.id).unwrap().unwrap();
    assert_eq!(std::fs::read(&meta.snapshot_path).unwrap(), b"s");
    let mem = std::fs::read(&meta.mem_file_path).unwrap();
    assert_eq!(mem.len(), 8 << 20);
    let used = (0..).zip(mem).filter(|(_, b)| *b != 0).map(|(at, _)| at);
    assert_eq!(used.collect::<Vec<u64>>(), USED);
}

/// A full disk, say. The app did nothing wrong.
#[tokio::test]
async fn a_failed_snapshot_leaves_an_idle_vm_running() {
    let vm = Vm::running("sleeps-fails", Makes::Fails).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

#[tokio::test]
async fn a_vm_that_must_stop_stops_without_a_snapshot_too() {
    let vm = Vm::running("sleeps-must", Makes::Fails).await;
    vm.sleep(true).await.unwrap().unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
}

/// Nobody can call off the sleep of a VM that must stop.
#[tokio::test]
async fn a_vm_that_must_stop_has_no_say() {
    let vm = Vm::running("sleeps-quota", Makes::Endless).await;
    let sleep = vm.sleep(true);
    vm.copying().await;
    vm.platform.lock().await.sleeps.call_off(vm.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernating));
    assert!(!vm.resumed());
    sleep.abort();
}

/// Over quota while it falls asleep: neither a visitor nor a failure brings it back.
#[tokio::test]
async fn an_idle_vm_that_must_stop_by_now_doesnt_run_on() {
    let vm = Vm::running("sleeps-late", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    vm.sleep(true).await.unwrap().unwrap();
    vm.platform.lock().await.sleeps.call_off(vm.id);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernating));
    // As if its copy had failed.
    vm.platform.lock().await.sleeps.going[vm.id]
        .calls
        .off
        .cancel();
    sleep.await.unwrap().unwrap();
    vm.assert_stopped().await;
    assert!(!vm.resumed());
}

/// Its disk may already be another VM's: it must never write to it again.
#[tokio::test]
async fn a_superseded_vm_is_never_resumed() {
    let vm = Vm::running("sleeps-old", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    {
        let mut plat = vm.platform.lock().await;
        plat.vm_incarnations.retire(vm.id);
        plat.sleeps.call_off(vm.id);
    }
    sleep.await.unwrap().unwrap();
    assert!(!vm.resumed() && !vm.alive());
    assert_eq!(vm.state().await, Some(VmLifecycle::Hibernated));
    assert!(!vm.platform.lock().await.vms.contains_key(vm.id));
}

#[tokio::test]
async fn deleting_a_project_doesnt_wait_for_its_sleep() {
    let vm = Vm::running("sleeps-gone", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    // It fails to remove the network device that there isn't.
    let _ = timeout(SOON, handle_teardown(vm.id, &vm.platform))
        .await
        .expect("at once");
    sleep.await.unwrap().unwrap();
    assert!(!vm.alive());
    assert_eq!(vm.state().await, None);
}

/// Up again and re-adoptable before the server exits, and nobody goes to sleep after that.
#[tokio::test]
async fn the_servers_end_wakes_who_is_falling_asleep() {
    let vm = Vm::running("sleeps-end", Makes::Endless).await;
    let sleep = vm.sleep(false);
    vm.copying().await;
    end_all(&vm.platform).await;
    vm.assert_goes_on().await;
    sleep.await.unwrap().unwrap();
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

/// Firecracker does the guest's I/O on the thread that answers: on a busy disk a pause may take long
/// and fail, which is no reason to kill the VM, nor to leave it half stopped.
#[tokio::test]
async fn a_pause_that_fails_late_leaves_an_idle_vm_running() {
    let vm = Vm::running("sleeps-pause", Makes::PauseFails).await;
    vm.sleep(false).await.unwrap().unwrap();
    vm.assert_goes_on().await;
}

/// Without the RAM for a snapshot Firecracker writes it to the disk, which can't be interrupted:
/// whoever waits gets the VM's end instead, not one error after another.
#[tokio::test]
async fn nobody_waits_long_for_a_snapshot_that_cant_be_called_off() {
    for (id, must_stop) in [("sleeps-ram-a", false), ("sleeps-ram-b", true)] {
        let vm = Vm::running(id, Makes::Hangs).await;
        let dir = vm.dir.path().join("snap");
        let mut plat = vm.platform.lock().await;
        let calls = plat.sleeps.begin(id).unwrap();
        let fc = plat.vms.remove(id).unwrap();
        let taking = tokio::spawn(async move { take_snapshot(&fc, &dir, None, &calls).await });
        vm.asked_for("PUT /snapshot/create").await;
        tokio::time::pause();
        let asked = Instant::now();
        if must_stop {
            plat.sleeps.must_stop(id);
        } else {
            plat.sleeps.call_off(id);
        }
        let e = taking.await.unwrap().unwrap_err();
        assert!(e.is::<Hung>(), "{e:#}");
        assert!(asked.elapsed() < Duration::from_secs(20));
        tokio::time::resume();
    }
}

/// The VM must be able to sleep if its memory can't be read in, only not so well.
#[tokio::test]
async fn memory_is_read_in_or_done_without() {
    let vm = Vm::running("sleeps-read", Makes::Small).await;
    assert!(ready_to_sleep(&vm.platform, vm.id).await);
    assert!(ready_to_sleep(&vm.platform, "sleeps-nobody").await);
}
