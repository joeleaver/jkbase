//! Test fixtures for code that routes to a server process or waits on its readiness.

use super::{ContainerSupervisor, ManagedServer, ServerManifest};
use crate::log_sink::LogSink;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::RwLock;

/// A port nothing is listening on, and that nothing else in the test run will be handed. A port
/// picked with `bind(:0)` and released is back in the kernel's pool: a parallel test's own
/// `bind(:0)` can take it before the caller does. So count up below the ephemeral range (Linux
/// default 32768..), from a start that differs per process. Checked by connecting, not binding:
/// a probe listener could outlive its drop (see [`until_refused`]) and still hold the port.
pub(crate) async fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    const BASE: u32 = 20_000;
    const SPAN: u32 = 12_000;
    let start = std::process::id().wrapping_mul(64);
    for _ in 0..SPAN {
        let n = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = (BASE + n % SPAN) as u16;
        if refuses(port).await {
            return port;
        }
    }
    panic!("no free port in {BASE}..{}", BASE + SPAN);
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
    let server = |&(name, port): &(&str, u16)| {
        let manifest = ServerManifest {
            port,
            cmd: Vec::new(),
            env: HashMap::new(),
            working_dir: None,
            health_check: None,
            volumes: Vec::new(),
        };
        ManagedServer::new(name.into(), manifest, PathBuf::new(), None, alive_child())
    };
    ContainerSupervisor {
        servers: RwLock::new(servers.iter().map(server).collect()),
        ..ContainerSupervisor::new(PathBuf::new(), HashMap::new(), Arc::new(LogSink::new()))
    }
}
