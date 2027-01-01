//! A start whose look at a VM hangs, and a stand-in for Firecracker that has a disk open.

use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

/// The start goes on, and the VM stays locked for as long as the hanging work may touch it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_waits_only_so_long_for_one_vm() {
    let locks = crate::vm_lock::VmLocks::default();
    let lock = locks.try_lock("a").unwrap();
    let (go, hangs) = std::sync::mpsc::channel::<()>();
    let begun = Instant::now();
    settle_within(Duration::from_millis(200), "a".into(), move || {
        let _ = hangs.recv();
        drop(lock);
        Ok(())
    })
    .await;
    assert!(begun.elapsed() < Duration::from_secs(3));
    assert!(locks.try_lock("a").is_none());
    drop(go);
    let lock = locks.lock("a", Duration::from_secs(5)).await;
    drop(lock.expect("locked for good"));
}

/// Whichever of the two hangs, the other gets done.
#[test]
fn neither_the_look_nor_the_answer_waits_for_the_other() {
    const LONG: Duration = Duration::from_secs(10);
    let (tell, looked) = std::sync::mpsc::channel();
    let look = move || tell.send(()).is_ok();
    assert_eq!(
        side_by_side(look, || looked.recv_timeout(LONG).is_ok()),
        (true, true)
    );
    let (tell, asked) = std::sync::mpsc::channel();
    let (asked, ask) = (std::sync::Mutex::new(asked), move || tell.send(()).is_ok());
    assert_eq!(
        side_by_side(|| asked.lock().unwrap().recv_timeout(LONG).is_ok(), ask),
        (true, true)
    );
}

/// Found by its command line as Firecracker is, answers on its socket, and moves its open disk when it
/// is told to. Says each request on stdout; `stuck`: refuses to resume.
const FC: &str = r#"
import json, os, socket, sys
sock, disk, state, stuck = sys.argv[2:6]
fd = os.open(disk, os.O_RDWR)
l = socket.socket(socket.AF_UNIX); l.bind(sock); l.listen(8)
print("up", flush=True)
while True:
    c, _ = l.accept()
    f = c.makefile("rb")
    while True:
        line = f.readline()
        if not line: break
        n = 0
        while (h := f.readline().strip()):
            k, v = h.split(b":", 1)
            if k.lower() == b"content-length": n = int(v)
        body = json.loads(f.read(n) or b"{}")
        print(line.decode().strip(), body, flush=True)
        ok = True
        if "path_on_host" in body:
            new = os.open(body["path_on_host"], os.O_RDWR); os.close(fd); fd = new
        elif body.get("state") == "Resumed":
            ok = stuck != "stuck"
            if ok: state = "Running"
        elif "state" in body: state = body["state"]
        if line.startswith(b"GET"):
            b = json.dumps({"state": state}).encode()
            say = b"200 OK\r\nContent-Length: %d\r\n\r\n" % len(b) + b
        elif ok: say = b"204 No Content\r\n\r\n"
        else: say = b"400 Bad Request\r\nContent-Length: 0\r\n\r\n"
        try: c.sendall(b"HTTP/1.1 " + say)
        except OSError: break
"#;

pub(crate) struct Fc {
    child: Child,
    pub pid: u32,
    pub starttime: u64,
    heard: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Fc {
    pub(crate) fn start(sock: &Path, disk: &Path, state: &str, stuck: bool) -> Self {
        use std::os::unix::process::CommandExt;
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let mut child = Command::new("python3")
            .arg0("firecracker")
            .args(["-c", FC, "--api-sock"])
            .args([sock, disk])
            .args([state, if stuck { "stuck" } else { "" }])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut up = String::new();
        out.read_line(&mut up).unwrap();
        assert_eq!(up, "up\n");
        let heard: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let to = heard.clone();
        std::thread::spawn(move || {
            for line in out.lines().map_while(|l| l.ok()) {
                to.lock().unwrap().push(line);
            }
        });
        Self {
            pid: child.id(),
            starttime: proc_starttime(child.id()).unwrap(),
            child,
            heard,
        }
    }

    pub(crate) fn runs(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Answers nobody until it is told to go on.
    pub(crate) fn hang(&self, yes: bool) {
        let signal = if yes { libc::SIGSTOP } else { libc::SIGCONT };
        // SAFETY: no pointers; the child is ours and not reaped yet.
        assert_eq!(unsafe { libc::kill(self.pid as i32, signal) }, 0);
    }

    pub(crate) fn heard(&self) -> Vec<String> {
        self.heard.lock().unwrap().clone()
    }
}

impl Drop for Fc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::io::stderr().flush();
    }
}

/// No command line is believed: a VM's record and its jail say where it may be, and it is
/// asked only if it is the one that answers there.
#[tokio::test(flavor = "multi_thread")]
async fn a_jailed_vm_is_found_by_its_record_and_asked_only_as_itself() {
    let h = crate::vm_test_host::Host::new();
    let platform = &h.planes.platform;
    let site = Site::of(platform, "shop.mail").await.unwrap();
    let (launcher, dir, locks) = {
        let plat = h.plat().await;
        (
            Launcher::of(&plat),
            plat.data_dir.clone(),
            plat.vm_locks.clone(),
        )
    };
    let me = std::process::id();
    let jails = vm_paths::jails(&dir, VmRole::Mail);
    let run = |release: &str| {
        let sock = jails
            .join(release)
            .join("shop/root")
            .join(jkbase_orch::jailer::API_SOCKET);
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        sock
    };
    let (old, sock) = (run("a-release-before"), run("firecracker"));
    let ids = ["shop.mail".to_string(), "app".to_string()];
    let left = || left_running(&launcher, &site.runtime_dir, &ids);
    assert!(left().is_empty(), "no record: it was being stopped");
    let record = |pid| {
        let began = proc_starttime(pid).unwrap();
        let rec = onbox::record("shop.mail", pid, began, Path::new("/dev/loop-n"));
        std::fs::create_dir_all(&site.runtime_dir).unwrap();
        handoff::write(&site.runtime_dir, "shop.mail", &rec).unwrap();
    };
    record(me);
    let vm = left().pop().unwrap();
    assert_eq!((vm.id.as_str(), vm.pid), ("shop.mail", me));
    let mut socks = vm.socks.clone();
    socks.sort();
    let beside = site.runtime_dir.join("shop.mail/firecracker.sock");
    assert_eq!(socks, [old, sock.clone(), beside]);

    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let heard = asked.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        for conn in listener.incoming() {
            // Any request will do: it gets no answer.
            if matches!(conn.unwrap().read(&mut [0; 64]), Ok(1..)) {
                heard.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });
    let asks = || asked.load(std::sync::atomic::Ordering::SeqCst);
    let lock = locks.try_lock("shop.mail").unwrap();
    // The socket in the jail is another process's.
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    record(other.id());
    settle_vm(&lock, &site, other.id(), &vm.socks).unwrap();
    assert_eq!(asks(), 0);
    record(me);
    settle_vm(&lock, &site, me, &vm.socks).unwrap();
    assert_ne!(asks(), 0, "it wasn't asked whether it is paused");
    let _ = other.kill();
    let _ = other.wait();
}

/// A server that died in a step's pause: no copy's device tells of it, only the ledger's page.
#[tokio::test(flavor = "multi_thread")]
async fn a_vm_that_a_step_left_paused_is_resumed() {
    let h = crate::vm_test_host::Host::new();
    let platform = &h.planes.platform;
    let run = Site::of(platform, "vmops-a").await.unwrap().runtime_dir;
    let marks = h.dir.path().join("marks");
    std::fs::create_dir(&marks).unwrap();
    let left = |id: &str| {
        let disk = h.dir.path().join(format!("{id}.disk"));
        std::fs::write(&disk, "").unwrap();
        let sock = run.join(id).join("firecracker.sock");
        let fc = Fc::start(&sock, &disk, "Paused", false);
        let rec = onbox::record(id, fc.pid, fc.starttime, Path::new("/dev/loop-n"));
        handoff::write(&run, id, &rec).unwrap();
        fc
    };
    let (stepped, other) = (left("vmops-a"), left("vmops-b"));
    let page = format!("{} {} {}\n", unix_now(), stepped.pid, stepped.starttime);
    std::fs::write(marks.join("jkbase-disk-steps-vmops-a"), page).unwrap();
    settle_by(platform, &marks).await;
    let resumed = |fc: &Fc| fc.heard().iter().any(|l| l.contains("Resumed"));
    crate::vm_test_host::until("it is resumed", async || resumed(&stepped)).await;
    assert!(other.heard().is_empty(), "nobody's business");
}
