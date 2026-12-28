use super::*;
use crate::adoption::proc_starttime;
use crate::disk_moves::held::NotHeld;
use crate::disk_moves::pace::make_ready;
use crate::disk_moves::{Records, Vm};
use jkbase_orch::vm::DataDrive;
use jkbase_substrate::disk_copy::Doubt;
use std::io::Read;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A Firecracker's drives, each with whether it is limited, and what it was asked.
#[derive(Default)]
struct Drives {
    limited: Vec<(&'static str, bool)>,
    asked: Vec<String>,
    /// It is in its guest's I/O that long before each answer.
    busy: Duration,
    /// Refuses to limit this one.
    refuses: Option<&'static str>,
}

struct Fc {
    api: Api,
    is: Arc<Mutex<Drives>>,
    dir: tempfile::TempDir,
}

impl Fc {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let is = Arc::new(Mutex::new(Drives {
            limited: vec![("rootfs", false), ("data", false)],
            ..Default::default()
        }));
        let state = is.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                let mut buf = [0; 4096];
                while let Ok(n @ 1..) = conn.read(&mut buf) {
                    let busy = state.lock().unwrap().busy;
                    std::thread::sleep(busy);
                    let request = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = state.lock().unwrap().answer(&request);
                    let len = body.len();
                    let _ = write!(
                        conn,
                        "HTTP/1.1 {status} \r\nContent-Length: {len}\r\n\r\n{body}"
                    );
                }
            }
        });
        Self {
            api: Api { socket, pid: None },
            is,
            dir,
        }
    }

    fn quiet(&self) -> Quiet {
        let me = std::process::id();
        Quiet::at(self.dir.path(), me, proc_starttime(me).unwrap())
    }

    fn limited(&self) -> usize {
        let is = self.is.lock().unwrap();
        is.limited.iter().filter(|d| d.1).count()
    }

    fn is_free_soon(&self) {
        let until = Instant::now() + Duration::from_secs(20);
        while self.limited() > 0 || self.quiet().mark().exists() {
            assert!(Instant::now() < until, "still held");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drives {
    fn answer(&mut self, request: &str) -> (u16, String) {
        let line = request.lines().next().unwrap().to_string();
        let limits = request.contains(r#""size":1"#);
        let drive = line.split(' ').nth(1).unwrap();
        let drive = drive.strip_prefix("/drives/").map(str::to_string);
        let config = line.contains("/vm/config");
        self.asked.push(line);
        if let Some(id) = drive {
            if limits && self.refuses == Some(&*id) {
                return (400, "no".into());
            }
            self.limited.iter_mut().find(|d| d.0 == id).unwrap().1 = limits;
        }
        if !config {
            return (200, "{}".into());
        }
        let one = |(id, limited): &(&str, bool)| {
            let limiter = limited.then_some(serde_json::json!({"ops": {"size": 1}}));
            serde_json::json!({"drive_id": id, "rate_limiter": limiter})
        };
        let drives: Vec<_> = self.limited.iter().map(one).collect();
        (200, serde_json::json!({ "drives": drives }).to_string())
    }
}

struct NoRecords;

impl Records for NoRecords {
    fn name(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}

fn vm<'a>(fc: &'a Fc, drive: &'a DataDrive, quiet: Option<Quiet>) -> Vm<'a> {
    Vm {
        api: &fc.api,
        drive_id: "data",
        drive,
        records: &NoRecords,
        held: &NotHeld,
        doubt: Doubt::new("/nonexistent/doubt", "none"),
        budget: Duration::from_millis(200),
        quiet,
        at: &|_| {},
    }
}

/// The root's reads wait for the same disk as the data's.
#[test]
fn every_drive_is_held_until_the_pause_is_over() {
    let fc = Fc::new();
    let node = DataDrive::default();
    let vm = vm(&fc, &node, Some(fc.quiet()));
    let holding = make_ready(&vm, "x", |_| {
        assert_eq!(fc.limited(), 2, "pushed before it was held");
        Ok(())
    });
    let holding = holding.unwrap();
    assert!(holding.is_some() && fc.limited() == 2 && fc.quiet().mark().exists());
    // Not twice: the first one's end would lift the second's.
    assert!(fc.quiet().hold(&fc.api).is_err());
    assert_eq!(fc.limited(), 2);
    drop(holding);
    assert!(fc.limited() == 0 && !fc.quiet().mark().exists());
}

#[test]
fn a_move_that_isnt_made_leaves_nothing_held() {
    let fc = Fc::new();
    let node = DataDrive::default();
    let vm = vm(&fc, &node, Some(fc.quiet()));
    assert!(make_ready(&vm, "x", |_| bail!("the push failed")).is_err());
    fc.is_free_soon();
    // Half held.
    fc.is.lock().unwrap().refuses = Some("data");
    assert!(fc.quiet().hold(&fc.api).is_err());
    fc.is_free_soon();
}

/// Its answer to the lift is late: it is asked again until it is known.
#[test]
fn a_hold_whose_lift_is_not_answered_is_lifted_in_the_end() {
    let fc = Fc::new();
    let quiet = fc.quiet();
    let holding = quiet.hold(&fc.api).unwrap();
    fc.is.lock().unwrap().busy = Duration::from_millis(1300);
    let begun = Instant::now();
    drop(holding);
    // The VM's lock is held meanwhile.
    assert!(begun.elapsed() < Duration::from_secs(3));
    assert!(fc.quiet().mark().exists(), "forgotten while held");
    fc.is_free_soon();
}

#[test]
fn the_next_server_lifts_what_a_dead_one_held() {
    let fc = Fc::new();
    let quiet = fc.quiet();
    std::mem::forget(quiet.hold(&fc.api).unwrap());
    let gone = Quiet::at(fc.dir.path(), quiet.pid, quiet.starttime + 1);
    std::fs::write(gone.mark(), "/nonexistent").unwrap();
    assert_eq!(fc.limited(), 2);
    lift_the_left(fc.dir.path()).unwrap();
    fc.is_free_soon();
    assert!(!gone.mark().exists());
}

/// A mark that is no file, as one that can't be read: the others are seen to all the same, and the VM
/// itself is let go of when it is looked at, whatever its mark says.
#[test]
fn a_mark_that_cant_be_read_keeps_no_vm_held() {
    let fc = Fc::new();
    let me = fc.quiet();
    std::mem::forget(me.hold(&fc.api).unwrap());
    std::fs::remove_file(me.mark()).unwrap();
    std::fs::create_dir(me.mark()).unwrap();
    let gone = Quiet::at(fc.dir.path(), me.pid, me.starttime + 1);
    std::fs::write(gone.mark(), "/nonexistent").unwrap();
    lift_the_left(fc.dir.path()).unwrap();
    assert!(!gone.mark().exists());
    assert_eq!(fc.limited(), 2, "nobody could know");
    std::fs::remove_dir(me.mark()).unwrap();
    me.clone().lift_if_held(fc.api.clone());
    fc.is_free_soon();
    // Both ways came to it: the later one is done as well.
    me.lift(&fc.api, ANSWER_WAIT).unwrap();
}

/// It sleeps, or it was stopped: a retry ends with it, and leaves no mark for a later VM.
#[test]
fn a_vm_that_is_gone_is_no_longer_asked() {
    let fc = Fc::new();
    let mut child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let quiet = Quiet::at(
        fc.dir.path(),
        child.id(),
        proc_starttime(child.id()).unwrap(),
    );
    let holding = quiet.hold(&fc.api).unwrap();
    std::fs::remove_file(&fc.api.socket).unwrap();
    drop(holding);
    assert!(quiet.mark().exists(), "forgotten while it runs");
    child.kill().unwrap();
    child.wait().unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while quiet.mark().exists() {
        assert!(Instant::now() < until, "asked for ever");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Neither its I/O is touched nor its copy refused, however slow it is.
#[test]
fn an_apps_move_is_made_as_ever() {
    let fc = Fc::new();
    fc.is.lock().unwrap().busy = Duration::from_millis(300);
    let node = DataDrive::default();
    let vm = vm(&fc, &node, None);
    let ready = make_ready(&vm, "x", |_| panic!("pushed once more"));
    assert!(ready.unwrap().is_none());
    let asked = fc.is.lock().unwrap().asked.clone();
    assert!(asked.iter().all(|a| a.starts_with("GET / ")), "{asked:?}");
}
