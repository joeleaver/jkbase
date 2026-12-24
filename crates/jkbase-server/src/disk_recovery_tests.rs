//! What a start does when the settling of a VM hangs, or its disk is another server's.

use super::*;
use jkbase_control::store::Store;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};

/// A process that has the socket's path on its command line, as Firecracker has.
struct Fc {
    child: Option<Child>,
    pid: u32,
    _stdin: std::process::ChildStdin,
}

impl Fc {
    fn start(sock: &Path) -> Self {
        let mut child = Command::new("sh")
            .args(["-c", "echo up; read x"])
            .arg(sock)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let _stdin = child.stdin.take().unwrap();
        let mut up = String::new();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        out.read_line(&mut up).unwrap();
        Self {
            pid: child.id(),
            child: Some(child),
            _stdin,
        }
    }

    /// Reaped as soon as it dies, as by init.
    fn watched(&mut self) -> std::thread::JoinHandle<std::process::ExitStatus> {
        let mut child = self.child.take().unwrap();
        std::thread::spawn(move || child.wait().unwrap())
    }
}

fn platform(dir: &Path) -> Arc<Mutex<PlatformState>> {
    let store = Store::open(&dir.join("control.redb")).unwrap();
    Arc::new(Mutex::new(PlatformState::for_test(dir, store)))
}

/// The start goes on, the VM is stopped rather than left to run unmanaged, and its disk stays locked
/// for as long as the hanging work may touch it, and no longer.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_waits_only_so_long_for_one_vm() {
    let dir = tempfile::tempdir().unwrap();
    let platform = platform(dir.path());
    let sock = dir.path().join("firecracker.sock");
    let mut fc = Fc::start(&sock);
    let (pid, ended) = (fc.pid, fc.watched());
    let (go, hangs) = std::sync::mpsc::channel::<()>();
    let (told, given_up) = std::sync::mpsc::channel();
    let begun = Instant::now();
    let wait = Duration::from_millis(200);
    settle_within(&platform, wait, "a".into(), pid, sock, move |_, s| {
        let _ = hangs.recv();
        told.send(s.given_up.load(Ordering::SeqCst)).unwrap();
        Ok(())
    })
    .await;
    assert!(begun.elapsed() < Duration::from_secs(3));
    while !ended.is_finished() {
        assert!(begun.elapsed() < Duration::from_secs(5), "still running");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (locks, lease) = {
        let plat = platform.lock().await;
        (plat.vm_locks.clone(), plat.lease.clone())
    };
    assert!(locks.try_lock("a").is_none());
    assert!(locks.try_lock("b").is_some());
    drop(go);
    assert!(given_up.recv().unwrap(), "it isn't told");
    let lock = locks.lock("a", Duration::from_secs(5)).await;
    drop(lock.expect("locked for good"));
    let until = Instant::now() + Duration::from_secs(5);
    while lease
        .acquire("a", "test-host", DISK_LEASE_TTL)
        .await
        .is_err()
    {
        assert!(Instant::now() < until, "the lease is lost");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Another live server has the disk: its VM is left alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_peers_vm_is_not_settled() {
    let dir = tempfile::tempdir().unwrap();
    let platform = platform(dir.path());
    let peer = jkbase_substrate::FlockLease::open(dir.path().join("leases"), "peer").unwrap();
    let _held = jkbase_substrate::Lease::acquire(&peer, "a", "peer", DISK_LEASE_TTL)
        .await
        .unwrap();
    let sock = dir.path().join("firecracker.sock");
    let mut fc = Fc::start(&sock);
    let wait = Duration::from_secs(5);
    settle_within(&platform, wait, "a".into(), fc.pid, sock, |_, _| {
        panic!("touched")
    })
    .await;
    let child = fc.child.as_mut().unwrap();
    assert!(child.try_wait().unwrap().is_none(), "stopped");
    child.kill().unwrap();
    child.wait().unwrap();
}
