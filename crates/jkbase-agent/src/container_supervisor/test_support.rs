//! Test fixtures for code that routes to a server process or waits on its readiness.

use super::start::Spec;
use super::{ContainerSupervisor, ServerManifest};
use crate::log_sink::LogSink;
use anyhow::Result;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};

/// A port nothing is listening on, and that nothing else in the test run will be handed. A port
/// picked with `bind(:0)` and released is back in the kernel's pool: a parallel test's own
/// `bind(:0)` can take it before the caller does. So count up below the ephemeral range (Linux
/// default 32768..), from a start that differs per process. Under nextest each test is a process and
/// two starts can meet, so a port is also [`claimed`]. Checked by connecting, not binding: a probe
/// listener could outlive its drop (see [`until_refused`]) and still hold the port.
pub(crate) async fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    const BASE: u32 = 20_000;
    const SPAN: u32 = 12_000;
    let start = std::process::id().wrapping_mul(64);
    for _ in 0..SPAN {
        let n = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = (BASE + n % SPAN) as u16;
        if claimed(port) && refuses(port).await {
            return port;
        }
    }
    panic!("no free port in {BASE}..{}", BASE + SPAN);
}

/// Takes `port` for this process against every other test process: a lock on a file named for it,
/// held until the process ends. False if another has it.
fn claimed(port: u16) -> bool {
    let path = std::env::temp_dir().join(format!("jkbase-agent-test-port-{port}"));
    let mut open = std::fs::OpenOptions::new();
    match open.create(true).truncate(false).write(true).open(path) {
        Ok(f) if f.try_lock().is_ok() => {
            std::mem::forget(f);
            true
        }
        _ => false,
    }
}

/// Wait until connects to `port` are refused, after its listener was dropped. Dropping it isn't
/// enough: a child another test is spawning holds a copy of every open fd between fork and exec,
/// which keeps the socket open a moment longer.
pub(crate) async fn until_refused(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !refuses(port).await {
        assert!(Instant::now() < deadline, "port {port} still accepts");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn refuses(port: u16) -> bool {
    matches!(
        TcpStream::connect(("127.0.0.1", port)).await,
        Err(e) if e.kind() == ErrorKind::ConnectionRefused
    )
}

/// A live child that stands in for a server process that hasn't bound its port.
pub(crate) fn alive_child() -> Child {
    Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// A supervisor of `servers` (name, port), in that order, each with a stand-in process.
pub(crate) fn supervising(servers: &[(&str, u16)]) -> ContainerSupervisor {
    let containers =
        ContainerSupervisor::new(PathBuf::new(), HashMap::new(), Arc::new(LogSink::new()));
    for &(name, port) in servers {
        let manifest = ServerManifest {
            port,
            cmd: Vec::new(),
            env: HashMap::new(),
            working_dir: None,
            health_check: None,
            volumes: Vec::new(),
        };
        let spec = Spec {
            name: name.into(),
            manifest,
            rootfs_dir: PathBuf::new(),
            layers: None,
        };
        containers.supervise(spec, alive_child());
    }
    containers
}

impl ContainerSupervisor {
    /// Starts servers by `spawn` from now on.
    pub(super) fn starting_by(
        mut self,
        spawn: impl Fn(&Spec) -> Result<Child> + Send + Sync + 'static,
    ) -> Self {
        self.spawn = Arc::new(spawn);
        self
    }

    /// Of a server's process, while it has one that isn't reaped.
    pub(super) fn pid(&self, name: &str) -> Option<i32> {
        let servers = self.servers();
        let server = servers.iter().find(|s| s.name == name).unwrap();
        Some(server.process.as_ref()?.id()? as i32)
    }

    /// End `name`'s process, and wait until it has. Nobody reaps it before the next health pass.
    pub(crate) fn end(&self, name: &str) {
        let pid = self.pid(name).unwrap();
        kill_now(pid);
        // SAFETY: an all-zero `siginfo_t` is valid, and lives until the call returns.
        let ended = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let id = pid as libc::id_t;
            libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT)
        };
        assert_eq!(ended, 0);
    }
}

/// Whether `pid` still exists, unreaped included.
pub(super) fn exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks.
    unsafe { libc::kill(pid, 0) == 0 }
}

pub(super) fn kill_now(pid: i32) {
    // SAFETY: a child of this test, not reaped yet.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
}

pub(crate) async fn until(what: &str, mut is: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !is() {
        assert!(Instant::now() < deadline, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// A disk that hangs, for the starts of one server: each waits until the test lets one through.
/// Dropped, they fail.
pub(crate) struct Hanging {
    let_through: mpsc::Sender<()>,
    begun: Arc<AtomicUsize>,
}

impl Hanging {
    /// `containers`, whose starts of `name` hang.
    pub(crate) fn start_of(
        name: &'static str,
        containers: ContainerSupervisor,
    ) -> (ContainerSupervisor, Self) {
        let (let_through, wait) = mpsc::channel();
        let (wait, begun) = (Mutex::new(wait), Arc::new(AtomicUsize::new(0)));
        let count = begun.clone();
        let containers = containers.starting_by(move |spec| {
            if spec.name == name {
                count.fetch_add(1, Ordering::SeqCst);
                wait.lock().unwrap().recv()?;
            }
            Ok(alive_child())
        });
        (containers, Self { let_through, begun })
    }

    pub(crate) fn begun(&self) -> usize {
        self.begun.load(Ordering::SeqCst)
    }

    pub(crate) fn let_one_through(&self) {
        self.let_through.send(()).unwrap();
    }
}
