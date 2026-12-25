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
