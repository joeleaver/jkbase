//! A VM for the tests of its sleep: a process that stands in for its Firecracker, that one's API,
//! and an agent.

use super::*;
use crate::adoption::proc_starttime;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::hibernate::{Why, hibernate_if_free};
use crate::log_shipper::LogShipper;
use crate::mail_vm::HEALTH_NAME;
use crate::vm_runtime::write_handoff_record;
use crate::vm_test_host::guest_mem;
use crate::wake::wake_project;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState, Store, VmAllocation};
use jkbase_proxy::WakeError;
use std::collections::VecDeque;
use std::os::unix::fs::FileExt;
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// What the stand-in for Firecracker makes of a snapshot.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Makes {
    /// 8 MiB of memory, two bytes of them used, as all of it is read. Straight to the disk it is the
    /// whole guest's, which is looked at only for its length.
    Small,
    /// One that lacks the last byte of its memory.
    CutShort,
    /// More than any copy gets done in a test.
    Endless,
    /// An error, as when the disk is full.
    Fails,
    /// The same, but only of the first.
    FailsOnce,
    /// Nothing: it never answers.
    Hangs,
    /// It never comes to one: the pause isn't answered before [`Vm::let_pause`].
    PauseWaits,
    /// More than gets done, and then it never answers the resume.
    ResumeHangs,
    /// An ordinary one, but the agent never answers a sync.
    SyncHangs,
    /// An ordinary one, but the agent says that the mail server isn't up.
    NotReady,
    /// An ordinary one, but the drive's switch isn't answered before [`Vm::let_go_on`].
    SwitchWaits,
    /// The same, but the connection ends without an answer to the switch.
    SwitchLost,
}

/// How the disk's copy takes a sleep.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Copy {
    /// The VM can leave the live device at once.
    Lets,
    /// Never: the disk hangs until the sleep gives up.
    HoldsOn,
    /// It lets the VM go, but its view can't be dropped.
    ViewStays,
    /// The VM can't leave the live device, ever.
    Stuck,
}

/// Notes in the VM's requests what is asked of the copy.
struct Copied {
    how: Copy,
    pid: u32,
    api: Arc<Api>,
}

impl Copied {
    fn note(&self, what: &str) {
        self.api.asked.lock().unwrap().push(format!("COPY {what}"));
    }
}

impl crate::disk_sleep::Copied for Copied {
    fn leave(
        &self,
        given_up: Arc<AtomicBool>,
        _: std::time::Instant,
    ) -> Result<Option<std::path::PathBuf>> {
        self.note("leave");
        if self.how == Copy::HoldsOn {
            while !given_up.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            bail!("given up");
        }
        Ok(Some("/dev/loop-b".into()))
    }

    fn on_loop(&self, may_be: bool) {
        let dead = proc_starttime(self.pid).is_none();
        self.note(match (may_be, dead) {
            (true, false) => "on its way to loop B",
            (false, true) => "VM dead",
            _ => "told something wrong",
        });
    }

    fn void(&self) {
        self.note("void");
    }

    fn end_view(&self) -> Result<()> {
        // A resume that didn't wait for this would come first.
        std::thread::sleep(Duration::from_millis(100));
        if self.how == Copy::ViewStays {
            bail!("reads in flight");
        }
        self.note("view gone");
        Ok(())
    }

    fn is_stuck(&self) -> bool {
        self.how == Copy::Stuck
    }
}

pub(super) const USED: [u64; 2] = [0, (8 << 20) - 1];

/// What a vCPU is told, and says when it did it.
#[derive(Clone, Copy, PartialEq)]
enum Tell {
    Pause,
    Resume,
    Save,
}

/// The vCPUs of an app VM and their answers, as Firecracker v1.15.1 deals with them.
#[derive(Default)]
struct Cpus {
    running: [bool; 4],
    /// Not read yet; `None` for a save refused by a running vCPU.
    answers: [VecDeque<Option<Tell>>; 4],
    told: usize,
}

impl Cpus {
    /// `late`: this vCPU answers what it is told as the how-manieth thing (from 0) only when nobody
    /// waits any more.
    fn tell(&mut self, tell: Tell, late: Option<(usize, usize)>) -> bool {
        let mut after = None;
        for cpu in 0..4 {
            let said = match tell {
                Tell::Save if self.running[cpu] => None,
                _ => Some(tell),
            };
            if tell != Tell::Save {
                self.running[cpu] = tell == Tell::Resume;
            }
            if late == Some((cpu, self.told)) {
                after = Some((cpu, said));
            } else {
                self.answers[cpu].push_back(said);
            }
        }
        self.told += 1;
        let mut read = self.answers.iter_mut().map(|a| a.pop_front());
        let fits = if tell == Tell::Save {
            // It reads on after a wrong answer, but not after none.
            let got: Option<Vec<_>> = read.collect();
            got.is_some_and(|got| got.iter().all(|a| *a == Some(tell)))
        } else {
            read.all(|a| a == Some(Some(tell)))
        };
        if let Some((cpu, said)) = after {
            self.answers[cpu].push_back(said);
        }
        fits
    }
}

struct Api {
    makes: Makes,
    guest_mem: u64,
    late: Option<(usize, usize)>,
    /// One thread does it all.
    thread: Mutex<()>,
    may_pause: Semaphore,
    cpus: std::sync::Mutex<Cpus>,
    /// The requests, also the agent's, in order.
    asked: std::sync::Mutex<Vec<String>>,
    refuses_syncs: AtomicBool,
}

impl Api {
    /// Whether it works out.
    async fn vm_request(&self, got: &str) -> bool {
        let _busy = self.thread.lock().await;
        let tell = |tell| self.cpus.lock().unwrap().tell(tell, self.late);
        if got.starts_with("PATCH") {
            if got.contains("Paused") {
                if self.makes == Makes::PauseWaits {
                    self.may_pause.acquire().await.unwrap().forget();
                }
                return tell(Tell::Pause);
            }
            if self.makes == Makes::ResumeHangs {
                std::future::pending::<()>().await;
            }
            return tell(Tell::Resume);
        }
        if self.makes == Makes::Hangs {
            std::future::pending::<()>().await;
        }
        let first = self.count("PUT /snapshot/create") == 1;
        if !tell(Tell::Save)
            || self.makes == Makes::Fails
            || (self.makes == Makes::FailsOnce && first)
        {
            return false;
        }
        let body: serde_json::Value =
            serde_json::from_str(got.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let open = |name: &str| {
            let path = body[name].as_str().unwrap();
            let mut o = std::fs::OpenOptions::new();
            o.create(true).write(true).truncate(true).open(path)
        };
        let state = open("snapshot_path").unwrap();
        state.write_all_at(b"s", 0).unwrap();
        let mem = open("mem_file_path").unwrap();
        let endless = matches!(self.makes, Makes::Endless | Makes::ResumeHangs);
        let in_ram = body["mem_file_path"]
            .as_str()
            .unwrap()
            .starts_with("/proc/");
        mem.set_len(match in_ram {
            _ if endless => 4 << 40,
            _ if self.makes == Makes::CutShort => self.guest_mem - 1,
            true => 8 << 20,
            false => self.guest_mem,
        })
        .unwrap();
        for at in USED {
            mem.write_all_at(b"m", at).unwrap();
        }
        true
    }

    fn count(&self, what: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|l| l.starts_with(what)).count()
    }
}

async fn answer(mut conn: impl AsyncRead + AsyncWrite + Unpin, api: Arc<Api>) {
    let mut buf = vec![0; 4096];
    let mut got = String::new();
    // A Firecracker client's PUT and PATCH end with a JSON body, all else has none.
    while !(got.contains("\r\n\r\n")
        && (got.ends_with('}') || got.starts_with("GET") || got.starts_with("POST")))
    {
        let n = conn.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    let mut line = got.lines().next().unwrap().to_string();
    if let Some(host) = line.find("http://") {
        let path = host + 7 + line[host + 7..].find('/').unwrap();
        line.replace_range(host..path, "");
    }
    let what = if got.contains("Paused") { "Paused" } else { "" };
    api.asked.lock().unwrap().push(format!("{line} {what}"));
    let sync = line.contains("/_jkbase/sync");
    if sync && api.makes == Makes::SyncHangs {
        std::future::pending::<()>().await;
    }
    let refused = sync && api.refuses_syncs.load(SeqCst);
    if line.starts_with("PATCH /drives/data") {
        match api.makes {
            Makes::SwitchWaits => api.may_pause.acquire().await.unwrap().forget(),
            Makes::SwitchLost => return,
            _ => {}
        }
    }
    let of_vm = line.starts_with("PATCH /vm ") || line.contains("/snapshot/create");
    let status = if !refused && (!of_vm || api.vm_request(&got).await) {
        "200 OK"
    } else {
        "400 Bad Request"
    };
    // As a mail VM's agent says it; nobody asks another's.
    let healthy = api.makes != Makes::NotReady;
    let server = serde_json::json!({ "name": HEALTH_NAME, "running": true, "healthy": healthy });
    let body = serde_json::json!({ "servers": [server] }).to_string();
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all((head + &body).as_bytes()).await;
    while conn.read(&mut buf).await.is_ok_and(|n| n > 0) {}
}

pub(super) struct Vm {
    pub(super) id: &'static str,
    pub(super) dir: tempfile::TempDir,
    pub(super) platform: Arc<Mutex<PlatformState>>,
    pub(super) routing: jkbase_proxy::RoutingTable,
    pub(super) shipper: Arc<LogShipper>,
    pub(super) ip: String,
    pid: u32,
    api: Arc<Api>,
}

impl Vm {
    /// `id` must be the test's own: Firecrackers are killed by it, on the whole machine.
    pub(super) async fn running(id: &'static str, makes: Makes) -> Self {
        Self::with_late_cpu(id, makes, None).await
    }

    /// `late`: see [`Cpus::tell`].
    pub(super) async fn with_late_cpu(
        id: &'static str,
        makes: Makes,
        late: Option<(usize, usize)>,
    ) -> Self {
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
            })
            .unwrap();
        let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        let run = vm_paths::run(dir.path(), id);
        std::fs::create_dir_all(run.join(id)).unwrap();
        let socket = UnixListener::bind(run.join(id).join("firecracker.sock")).unwrap();
        let api = Arc::new(Api {
            makes,
            guest_mem: guest_mem(id),
            late,
            thread: Mutex::new(()),
            may_pause: Semaphore::new(0),
            cpus: std::sync::Mutex::new(Cpus {
                running: [true; 4],
                ..Default::default()
            }),
            asked: Default::default(),
            refuses_syncs: Default::default(),
        });
        let serving = api.clone();
        tokio::spawn(async move {
            loop {
                let api = serving.clone();
                tokio::select! {
                    c = agent.accept() => { tokio::spawn(answer(c.unwrap().0, api)); }
                    c = socket.accept() => { tokio::spawn(answer(c.unwrap().0, api)); }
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
        plat.sleeps.rooms.in_test = Some(true);
        plat.sleeps.earlier_in_test = Some(false);
        let logs = dir.path().join("logs");
        let routing: jkbase_proxy::RoutingTable = Default::default();
        for key in [id.to_string(), jkbase_common::routing::vm_key(id)] {
            routing.write().await.insert(key, ip.clone());
        }
        Vm {
            id,
            platform: Arc::new(Mutex::new(plat)),
            routing,
            shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
            dir,
            ip,
            pid,
            api,
        }
    }

    /// Whether the VM was free for it, or told to stop.
    pub(super) fn sleep(&self, must: bool) -> JoinHandle<bool> {
        let (p, r, s) = (
            self.platform.clone(),
            self.routing.clone(),
            self.shipper.clone(),
        );
        let id = self.id;
        tokio::spawn(async move {
            let idle = Why::Idle { held: &|_| false };
            let why = if must { Why::MustStop } else { idle };
            hibernate_if_free(id, &p, &r, &s, why).await
        })
    }

    /// Until the snapshot is on its way to the disk.
    pub(super) async fn copying(&self) {
        let began = Instant::now();
        while !self.snapshots().iter().any(|d| d.join("mem").exists()) {
            assert!(began.elapsed() < Duration::from_secs(20), "no copy");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub(super) async fn asked_for(&self, what: &str) {
        let began = Instant::now();
        while self.asked(what) == 0 {
            assert!(began.elapsed() < Duration::from_secs(20), "no {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Whether the agent says from now on that it couldn't write everything out.
    pub(super) fn refuse_syncs(&self, refuse: bool) {
        self.api.refuses_syncs.store(refuse, SeqCst);
    }

    /// How often.
    pub(super) fn asked(&self, what: &str) -> usize {
        self.api.count(what)
    }

    /// From now on its disk is in a copy, and the VM on that one's live device.
    pub(super) async fn copied(&self, how: Copy) {
        let (pid, api) = (self.pid, self.api.clone());
        self.platform.lock().await.sleeps.copied_in_test = Some(Arc::new(Copied { how, pid, api }));
    }

    /// All that Firecracker and the disk's copy were asked, in order.
    pub(super) fn steps(&self) -> Vec<String> {
        let asked = self.api.asked.lock().unwrap();
        let steps = asked.iter().filter_map(|l| {
            Some(match l.as_str() {
                l if l.starts_with("PATCH /vm ") && l.contains("Paused") => "pause",
                l if l.starts_with("PATCH /vm ") => "resume",
                l if l.starts_with("PATCH /drives/data") => "switch",
                l if l.starts_with("PUT /snapshot/create") => "snapshot",
                l => l.strip_prefix("COPY ")?,
            })
        });
        steps.map(String::from).collect()
    }

    /// Answer what waits: a pause or a switch.
    pub(super) fn let_go_on(&self) {
        self.let_pause();
    }

    pub(super) fn let_pause(&self) {
        self.api.may_pause.add_permits(1);
    }

    /// As a server that took the VM over from another one would.
    pub(super) async fn adopt_anew(&self) {
        let run = self.dir.path().join("run");
        let since = proc_starttime(self.pid).unwrap();
        let vm = VmInstance::adopt(self.id, &run, self.pid, since, None);
        self.platform.lock().await.vms.insert(self.id.into(), vm);
    }

    pub(super) async fn visit(&self) -> std::result::Result<String, WakeError> {
        // Only what is deployed can be woken.
        let live = self.dir.path().join("hosting").join(self.id).join("live");
        std::fs::create_dir_all(live).unwrap();
        let (p, r, s) = (&self.platform, &self.routing, &self.shipper);
        wake_project(self.id, p.clone(), r.clone(), Default::default(), s.clone()).await
    }

    pub(super) fn planes(&self) -> crate::boot::Planes {
        crate::boot::Planes {
            platform: self.platform.clone(),
            routing: self.routing.clone(),
            domains: Default::default(),
            shipper: self.shipper.clone(),
        }
    }

    pub(super) fn snapshots(&self) -> Vec<std::path::PathBuf> {
        let root = self.dir.path().join("snapshots").join(self.id);
        let found = std::fs::read_dir(root).into_iter().flatten();
        found.map(|e| e.unwrap().path()).collect()
    }

    pub(super) fn alive(&self) -> bool {
        proc_starttime(self.pid).is_some()
    }

    /// Whether it was ever told to go on.
    pub(super) fn resumed(&self) -> bool {
        self.asked("PATCH /vm HTTP/1.1 Paused") < self.asked("PATCH /vm ")
    }

    fn runs(&self) -> bool {
        self.api.cpus.lock().unwrap().running == [true; 4]
    }

    pub(super) async fn state(&self) -> Option<VmLifecycle> {
        self.platform.lock().await.vm_states.get(self.id).copied()
    }

    /// The same VM as before its sleep, with all that belongs to it, and no snapshot of it.
    pub(super) async fn assert_goes_on(&self) {
        assert_eq!(self.state().await, Some(VmLifecycle::Running));
        assert!(self.alive() && self.runs());
        assert_eq!(self.routing.read().await.get(self.id), Some(&self.ip));
        let plat = self.platform.lock().await;
        assert!(plat.vms.contains_key(self.id) && plat.disk_tokens.contains_key(self.id));
        assert!(plat.sleeps.going.is_empty() && !plat.fc_stopping.contains_key(self.id));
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

    pub(super) async fn assert_stopped(&self) {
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
