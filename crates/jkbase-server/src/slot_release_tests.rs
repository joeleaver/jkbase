//! The release of retired slots, over a host whose links, sockets and tracked flows are made up.

use super::*;
use crate::boot::Planes;
use crate::build_orchestrator::net_host::{CmdFuture, OutputFuture};
use crate::log_shipper::LogShipper;
use crate::vm_ops::teardown;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{Project, ProjectState};
use std::collections::HashSet;
use std::sync::Mutex as StdMutex;

#[derive(Default)]
struct Fake {
    links: HashSet<String>,
    /// Peers of the host's sockets.
    sockets: Vec<String>,
    /// Source and destination of the tracked flows.
    flows: Vec<(String, String)>,
    /// Programs that fail and do nothing.
    broken: HashSet<&'static str>,
    log: Vec<String>,
}

#[derive(Default)]
struct FakeHost(StdMutex<Fake>);

impl FakeHost {
    fn exec(&self, program: &'static str, args: &[String]) -> Option<Vec<u8>> {
        let mut f = self.0.lock().unwrap();
        f.log.push(format!("{program} {}", args.join(" ")));
        if f.broken.contains(program) {
            return None;
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let had = f.flows.len();
        match (program, args.as_slice()) {
            ("ip", ["link", "delete", tap]) => drop(f.links.remove(*tap)),
            ("ss", ["-K", "dst", ip]) => f.sockets.retain(|s| s != ip),
            ("ss", ["-K", "-t", ..]) => {} // the probe's: nothing is destroyed
            ("conntrack", ["-D", "-s", ip]) => f.flows.retain(|(s, _)| s != ip),
            ("conntrack", ["-D", "-d", ip]) => f.flows.retain(|(_, d)| d != ip),
            ("conntrack", ["-L", side, ip]) => {
                let of = |(s, d): &&(String, String)| (if *side == "-s" { s } else { d }) == ip;
                return Some(b"flow\n".repeat(f.flows.iter().filter(of).count()));
            }
            other => panic!("unexpected {other:?}"),
        }
        // As the real one: nothing deleted is a failure.
        (program != "conntrack" || f.flows.len() < had).then(Vec::new)
    }

    fn with<T>(&self, f: impl FnOnce(&mut Fake) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
}

impl NetHost for FakeHost {
    fn run(&self, program: &'static str, args: Vec<String>) -> CmdFuture<'_> {
        let ok = self.exec(program, &args).is_some();
        Box::pin(async move { ok })
    }
    fn output(&self, program: &'static str, args: Vec<String>) -> OutputFuture<'_> {
        let out = self.exec(program, &args);
        Box::pin(async move { out })
    }
    fn run_blocking(&self, _: &'static str, _: Vec<String>) -> bool {
        unreachable!("the release never blocks")
    }
    fn link_exists(&self, dev: &str) -> bool {
        self.with(|f| f.links.contains(dev))
    }
}

/// No device of this machine is called that.
fn slot(octet: u8) -> (String, String, String) {
    (
        format!("jkbsr{octet}"),
        format!("172.16.0.{octet}"),
        String::new(),
    )
}

struct Fx {
    dir: tempfile::TempDir,
    store: Store,
    host: Arc<FakeHost>,
    releaser: Releaser,
    start: Instant,
}

const OLD: &str = "172.16.0.2";

impl Fx {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("control.redb")).unwrap();
        let host = Arc::new(FakeHost::default());
        let mut releaser = Releaser::new(store.clone(), String::new(), host.clone());
        releaser.destroys_sockets = true;
        Self {
            dir,
            store,
            host,
            releaser,
            start: Instant::now(),
        }
    }

    /// A VM had [`OLD`] and is gone, but not what the host had open to it.
    fn retired() -> Self {
        let fx = Self::new();
        assert_eq!(fx.next("srold"), OLD);
        fx.store.remove_vm_allocation("srold").unwrap();
        fx.leave_open();
        fx
    }

    fn leave_open(&self) {
        self.host.with(|f| {
            f.sockets = vec![OLD.into(), "172.16.0.9".into()];
            f.flows = vec![
                (OLD.into(), "192.0.2.1".into()),
                ("172.16.0.1".into(), OLD.into()),
                ("172.16.0.9".into(), "192.0.2.1".into()),
            ];
        });
    }

    /// The address that the new VM `id` gets.
    fn next(&self, id: &str) -> String {
        self.store.allocate_vm(id, "", &slot).unwrap().0.ip
    }

    async fn pass_at(&mut self, after: Duration) {
        self.releaser.pass(self.start + after).await;
    }

    fn held(&self) -> bool {
        !self.store.retired_slots("").unwrap().is_empty()
    }
}

/// The whole way: a deleted project's address goes to another only with nothing left on it.
#[tokio::test]
async fn a_deleted_projects_address_goes_on_only_when_clean() {
    let mut fx = Fx::new();
    assert_eq!(fx.next("srdeleted"), OLD);
    let plat = PlatformState::for_test(fx.dir.path(), fx.store.clone());
    let logs = fx.dir.path().join("logs");
    let planes = Planes {
        platform: Arc::new(Mutex::new(plat)),
        routing: Default::default(),
        domains: Default::default(),
        shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
    };
    teardown(planes, "srdeleted".into()).await.unwrap();
    fx.leave_open();
    assert_ne!(fx.next("srnext"), OLD);

    fx.pass_at(Duration::ZERO).await;
    fx.host.with(|f| {
        assert_eq!(f.sockets, ["172.16.0.9"], "only its own, and at once");
        assert_eq!(f.flows.len(), 1);
    });
    assert_ne!(fx.next("srearly"), OLD);
    // Somebody who had looked it up before connects late.
    fx.leave_open();
    fx.pass_at(REST - Duration::from_secs(1)).await;
    assert!(fx.held());
    fx.leave_open();
    fx.pass_at(REST).await;
    fx.host.with(|f| {
        assert_eq!(f.sockets, ["172.16.0.9"]);
        assert_eq!(f.flows.len(), 1);
    });
    assert_eq!(fx.next("srlate"), OLD);
}

#[tokio::test]
async fn a_slot_that_cant_be_cleaned_is_kept_until_it_can() {
    for broken in ["ss", "conntrack"] {
        let mut fx = Fx::retired();
        fx.host.with(|f| f.broken.insert(broken));
        fx.pass_at(Duration::ZERO).await;
        fx.pass_at(REST * 10).await;
        assert!(fx.held(), "{broken}");
        assert_ne!(fx.next("srnext"), OLD, "{broken}");
        fx.host.with(|f| f.broken.clear());
        fx.pass_at(REST * 11).await;
        assert!(!fx.held(), "{broken}");
    }
}

/// `ss -K` says nothing of a kernel that can't. The fake's destroys no real socket, so the probe
/// finds that out.
#[tokio::test]
async fn a_host_that_destroys_no_sockets_releases_nothing() {
    let mut fx = Fx::retired();
    fx.releaser.destroys_sockets = false;
    fx.pass_at(Duration::ZERO).await;
    fx.pass_at(REST).await;
    assert!(fx.held());
}

#[tokio::test]
async fn the_tap_goes_first() {
    let mut fx = Fx::retired();
    fx.host.with(|f| {
        f.links.insert("jkbsr2".into());
        f.broken.insert("ip");
    });
    fx.pass_at(Duration::ZERO).await;
    fx.host
        .with(|f| assert!(f.log.is_empty(), "its VM's end may still be at it"));
    fx.pass_at(REST).await;
    assert!(fx.held());
    fx.host.with(|f| {
        assert_eq!(f.log, ["ip link delete jkbsr2"]);
        f.broken.clear();
    });
    fx.pass_at(REST * 2).await;
    assert!(!fx.held());
    fx.host.with(|f| {
        assert_eq!(f.log[1], "ip link delete jkbsr2");
        assert_eq!(f.log[2], format!("ss -K dst {OLD}"));
    });
}

/// A server that starts later finds the slot, and lets it rest again.
#[tokio::test]
async fn a_restart_forgets_no_slot() {
    let mut fx = Fx::retired();
    fx.pass_at(Duration::ZERO).await;
    fx.releaser = Releaser::new(fx.store.clone(), String::new(), fx.host.clone());
    fx.releaser.destroys_sockets = true;
    fx.pass_at(REST).await;
    assert!(fx.held());
    fx.pass_at(REST * 2).await;
    assert_eq!(fx.next("srnext"), OLD);
}

/// Its VM comes back and goes again between two passes: the rest begins anew.
#[tokio::test]
async fn a_slot_taken_back_rests_from_its_last_end() {
    let mut fx = Fx::new();
    let project = Project {
        id: "srback".into(),
        name: "srback".into(),
        tenant_id: Some("t".into()),
        current_version: None,
        state: ProjectState::Active,
        vm_ip: None,
        domains: vec![],
        generation: None,
        offsite_backup: false,
    };
    fx.store.create_project(&project).unwrap();
    assert_eq!(fx.next("srback"), OLD);
    fx.store.remove_vm_allocation("srback").unwrap();
    fx.pass_at(Duration::ZERO).await;
    assert_eq!(fx.next("srback"), OLD);
    fx.store.remove_vm_allocation("srback").unwrap();
    fx.pass_at(REST).await;
    assert!(fx.held());
    fx.pass_at(REST * 2).await;
    assert!(!fx.held());
}
