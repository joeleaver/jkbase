//! A move's pause against a stand-in for Firecracker, without devices.

use super::held::{Held, NotHeld};
use super::pace::{fits, make_ready};
use super::*;
use crate::disk_sweep::Running;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::platform::PlatformState;
use jkbase_control::store::Store;
use jkbase_orch::vm::{JailConfig, VmInstance};
use jkbase_substrate::SubstrateError;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::runtime::Handle;

struct NoRecords;

impl Records for NoRecords {
    fn name(&self, _: &Path) -> Result<()> {
        Ok(())
    }
}

/// A jailed Firecracker's path: what it leads to, and what it can't be made to.
struct Node {
    on: Mutex<PathBuf>,
    refuses: Option<&'static str>,
}

impl Drive for Node {
    fn seen_as(&self, dev: &Path) -> Result<PathBuf> {
        if self.refuses.is_some_and(|r| Path::new(r) == dev) {
            bail!("no node");
        }
        *self.on.lock().unwrap() = dev.into();
        Ok("drives/data".into())
    }
}

/// Answers the drive's move with `status`, or ends the connection for 0. All it was asked is in the list.
fn firecracker(dir: &Path, status: u16) -> (Api, Arc<Mutex<Vec<String>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let heard = asked.clone();
    let hears = move |request| heard.lock().unwrap().push(request);
    (listens(dir, status, hears), asked)
}

/// As [`firecracker`], noting in `did` what it is told to do.
fn firecracker_tells(dir: &Path, status: u16, did: Arc<Mutex<Vec<String>>>) -> Api {
    let known = [
        ("/drives/", "move"),
        ("Paused", "pause"),
        ("Resumed", "resume"),
    ];
    listens(dir, status, move |request| {
        if let Some((_, what)) = known.iter().find(|(in_it, _)| request.contains(in_it)) {
            did.lock().unwrap().push(what.to_string());
        }
    })
}

fn listens(dir: &Path, status: u16, hears: impl Fn(String) + Send + 'static) -> Api {
    let socket = dir.join(format!("s{status}"));
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let mut conn = conn.unwrap();
            let mut buf = [0; 4096];
            // Each request comes in one write, after the answer to the last.
            while let Ok(n @ 1..) = conn.read(&mut buf) {
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let moves = request.contains("/drives/");
                hears(request);
                let status = if moves { status } else { 204 };
                if status == 0 {
                    break;
                }
                let _ = write!(conn, "HTTP/1.1 {status} \r\nContent-Length: 0\r\n\r\n");
            }
        }
    });
    Api { socket, pid: None }
}

fn moved(
    api: &Api,
    drive: &dyn Drive,
    work: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
) -> Result<Outcome> {
    let vm = Vm {
        api,
        drive_id: "data",
        drive,
        records: &NoRecords,
        held: &NotHeld,
        doubt: Doubt::new("/nonexistent/doubt", "none"),
        budget: Duration::from_secs(5),
        is_jailed: false,
        at: &|_| {},
    };
    pause_to_move(
        &vm,
        (Path::new("/dev/old"), Path::new("/dev/new")),
        &Parts::default(),
        work,
    )
}

#[test]
fn a_jailed_firecrackers_path_leads_to_where_the_vm_is() {
    let dir = tempfile::tempdir().unwrap();
    let node = |refuses| Node {
        on: Mutex::new("/dev/old".into()),
        refuses,
    };
    let on = |n: &Node| n.on.lock().unwrap().to_str().unwrap().to_string();
    let (yes, asked) = firecracker(dir.path(), 204);

    let n = node(None);
    let o = moved(&yes, &n, |go| go()).unwrap();
    assert_eq!((o.drive, on(&n)), (pause::Drive::New, "/dev/new".into()));
    let heard = asked.lock().unwrap().join("");
    assert!(heard.contains(r#""path_on_host":"drives/data""#), "{heard}");

    // Not jailed, it opens the device itself.
    moved(&yes, &DataDrive::default(), |go| go()).unwrap();
    let heard = asked.lock().unwrap().join("");
    assert!(heard.contains(r#""path_on_host":"/dev/new""#), "{heard}");

    // Moved, and something else went wrong after that.
    let n = node(None);
    let o = moved(&yes, &n, |go| go().and_then(|()| bail!("late"))).unwrap();
    assert_eq!((o.drive, on(&n)), (pause::Drive::New, "/dev/new".into()));

    // Refused; not asked for; not even paused.
    let (no, _) = firecracker(dir.path(), 400);
    let nobody = Api {
        socket: dir.path().join("none"),
        pid: None,
    };
    let n = node(None);
    let o = moved(&no, &n, |go| go()).unwrap();
    assert_eq!((o.drive, on(&n)), (pause::Drive::Old, "/dev/old".into()));
    let n = node(None);
    let o = moved(&yes, &n, |_| bail!("not ready")).unwrap();
    assert_eq!((o.drive, on(&n)), (pause::Drive::Old, "/dev/old".into()));
    let n = node(None);
    assert!(moved(&nobody, &n, |go| go()).is_err());
    assert_eq!(on(&n), "/dev/old");

    // No answer: it may still open that path.
    let (lost, _) = firecracker(dir.path(), 0);
    let n = node(None);
    let o = moved(&lost, &n, |go| go()).unwrap();
    assert_eq!(
        (o.drive, on(&n)),
        (pause::Drive::Unknown, "/dev/new".into())
    );
}

#[test]
fn a_path_that_cant_be_set_costs_no_pause_and_one_that_cant_be_put_back_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let (no, asked) = firecracker(dir.path(), 400);
    let node = |refuses| Node {
        on: Mutex::new("/dev/old".into()),
        refuses: Some(refuses),
    };
    assert!(moved(&no, &node("/dev/new"), |go| go()).is_err());
    assert!(asked.lock().unwrap().is_empty());
    let o = moved(&no, &node("/dev/old"), |go| go()).unwrap();
    let e = format!("{:#}", o.error.unwrap());
    assert!(e.contains("still leads") && e.contains("400"), "{e}");
}

/// Paused and resumed once and nothing else; and not even that if it can't be counted or doesn't fit.
#[test]
fn a_pause_without_a_move_ends_with_the_resume() {
    let dir = tempfile::tempdir().unwrap();
    let lock = crate::vm_lock::VmLocks::default().try_lock("shop").unwrap();
    let did = Arc::new(Mutex::new(Vec::new()));
    let api = firecracker_tells(dir.path(), 204, did.clone());
    let m = pause_and_resume(&lock, &api, || bail!("had its steps"));
    assert!(m.pause.is_none() && m.error.is_some() && did.lock().unwrap().is_empty());
    let m = pause_and_resume(&lock, &api, || Ok(()));
    assert!(m.on == On::Old && m.pause.is_some() && m.error.is_none());
    assert_eq!(*did.lock().unwrap(), ["pause", "resume"]);
    let nobody = Api {
        socket: dir.path().join("none"),
        pid: None,
    };
    let m = pause_and_resume(&lock, &nobody, || panic!("counted"));
    assert!(m.pause.is_none() && m.on == On::Old && m.error.is_some());
}

/// The copy job tells it from every other failure, whatever was said on top.
#[test]
fn a_held_loop_is_known_by_its_kind_in_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let (yes, _) = firecracker(dir.path(), 204);
    let held = || SubstrateError::LoopHeld {
        dev: "/dev/loop7".into(),
        waited: Duration::from_millis(100),
    };
    let o = moved(&yes, &DataDrive::default(), |go| {
        go()?;
        Err(held().into())
    });
    let m = Moved::after(o.unwrap());
    assert_eq!(m.on, On::New);
    let e = m.error.unwrap().context("the records");
    assert!(matches!(
        e.downcast_ref(),
        Some(SubstrateError::LoopHeld { dev, .. }) if dev == "/dev/loop7"
    ));
}

/// A jailed VM must never be sent the host's path: what moves it has the drive of its jail.
#[tokio::test]
async fn a_jailed_vm_that_runs_is_moved_by_the_drive_of_its_jail() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    let mut plat = PlatformState::for_test(dir.path(), store);
    let token = plat.lease.acquire("p", "test-host", DISK_LEASE_TTL).await;
    plat.disk_tokens.insert("p".into(), token.unwrap());
    let jail = JailConfig {
        jailer_bin: "/bin/jailer".into(),
        id: "p".into(),
        uid: 200_002,
        chroot_base: dir.path().join("jail"),
        cgroup_mount: "/sys/fs/cgroup".into(),
        parent_cgroup: "jkbase-mail".into(),
        api_socket: Default::default(),
        memory_max_bytes: 640 << 20,
        swap_max_bytes: 0,
        cpu_max: "100000 100000".into(),
        pids_max: 32,
        ram_snapshots: false,
    };
    let pid = std::process::id();
    let vm = VmInstance::adopt_unchecked_jail("p", &jail, dir.path(), pid, 1).unwrap();
    plat.vms.insert("p".into(), vm);
    let running = Running::of(&plat, "p", dir.path().into(), Handle::current()).unwrap();
    // Its own node is a block device's or none; the default drive hands any path on.
    let refused = running.drive.seen_as(Path::new("/dev/null")).unwrap_err();
    assert!(refused.to_string().contains("is not a block device"));
}

/// What the node leads to, what is held and what Firecracker is asked, in the order it happens.
struct Order {
    did: Arc<Mutex<Vec<String>>>,
    refuses: Option<&'static str>,
}

impl Order {
    fn step(&self, what: &str, dev: &Path) -> Result<()> {
        let step = format!("{what} {}", dev.display());
        if self.refuses == Some(step.as_str()) {
            bail!("no");
        }
        self.did.lock().unwrap().push(step);
        Ok(())
    }
}

impl Drive for Order {
    fn seen_as(&self, dev: &Path) -> Result<PathBuf> {
        self.step("name", dev).map(|()| "drives/data".into())
    }
}

impl Held for Order {
    fn also(&self, dev: &Path) -> Result<()> {
        self.step("also", dev)
    }

    fn only(&self, dev: &Path) -> Result<()> {
        self.step("only", dev)
    }
}

/// At no step does the path lead to a device that isn't held, nor is the VM on one.
#[test]
fn what_the_path_leads_to_is_held_first_and_let_go_of_last() {
    let (old, new) = (Path::new("old"), Path::new("new"));
    // By how Firecracker answers the move, and what is refused here.
    let run = |status: Option<u16>, refuses| {
        let dir = tempfile::tempdir().unwrap();
        let did = Arc::new(Mutex::new(Vec::new()));
        let order = Order {
            did: did.clone(),
            refuses,
        };
        let api = match status {
            Some(status) => firecracker_tells(dir.path(), status, did.clone()),
            None => Api {
                socket: dir.path().join("none"),
                pid: None,
            },
        };
        let vm = Vm {
            api: &api,
            drive_id: "data",
            drive: &order,
            records: &NoRecords,
            held: &order,
            doubt: Doubt::new("/nonexistent/doubt", "none"),
            budget: Duration::from_secs(5),
            is_jailed: false,
            at: &|_| {},
        };
        let o = pause_to_move(&vm, (old, new), &Parts::default(), |go| {
            go()?;
            order.step("left", old)
        });
        let failed = o.map_or(true, |o| o.error.is_some());
        let did = did.lock().unwrap().join(", ");
        (did, failed)
    };
    let is = |got: (String, bool), did: &str, failed| assert_eq!(got, (did.into(), failed));
    // Let go of in the pause, while the copy's step still has it open.
    let went = "also new, name new, pause, move, only new, left old, resume";
    is(run(Some(204), None), went, false);
    let stays = "also new, name new, pause, move, resume, name old, only old";
    is(run(Some(400), None), stays, true);
    is(
        run(None, None),
        "also new, name new, name old, only old",
        true,
    );
    // Nobody knows: both stay held.
    let (did, failed) = run(Some(0), None);
    assert!(failed && !did.contains("only"), "{did}");
    // It can't be led back.
    let led = "also new, name new, pause, move, resume";
    is(run(Some(400), Some("name old")), led, true);
    // Neither named nor paused.
    is(run(Some(204), Some("also new")), "", true);
    is(run(Some(204), Some("name new")), "also new", true);
}

/// Slow to write, slow to answer, and quick again: only then is anything paused.
#[test]
fn a_disk_too_slow_for_the_pause_costs_none() {
    let dir = tempfile::tempdir().unwrap();
    let budget = Duration::from_millis(200);
    let slow = Duration::from_millis(130);
    let did = Arc::new(Mutex::new(Vec::new()));
    let api = firecracker_tells(dir.path(), 204, did.clone());
    let pushes = |slow_ones: u32| {
        let mut n = 0;
        let fits = fits(&api, budget, |until| {
            assert!(until > Instant::now() && until <= Instant::now() + budget);
            n += 1;
            if n <= slow_ones {
                std::thread::sleep(slow);
            }
            Ok(())
        });
        (fits.map_err(|e| e.to_string()), n)
    };
    assert_eq!(pushes(0), (Ok(()), 1));
    assert_eq!(pushes(2), (Ok(()), 3));
    let (refused, n) = pushes(9);
    assert!(refused.unwrap_err().contains("too slow") && n == 3);
    // The push's own error is kept: a lost write isn't a slow disk.
    let lost = || SubstrateError::WriteLost("EIO".into());
    let e = fits(&api, budget, |_| Err(lost().into())).unwrap_err();
    assert!(matches!(
        e.downcast_ref(),
        Some(SubstrateError::WriteLost(_))
    ));
    // Firecracker is in its guest's I/O.
    let hangs = listens(&dir.path().join("."), 400, move |_| {
        std::thread::sleep(3 * budget)
    });
    let begun = Instant::now();
    assert!(fits(&hangs, budget, |_| Ok(())).is_err());
    assert!(begun.elapsed() < 2 * budget);
    assert!(did.lock().unwrap().is_empty(), "paused");
}

/// However slow it is, an app's move is made, as ever, and nothing more is written ahead of it.
#[test]
fn only_a_jailed_vms_move_is_refused_for_a_slow_disk() {
    let dir = tempfile::tempdir().unwrap();
    let budget = Duration::from_millis(200);
    let asked = Arc::new(Mutex::new(Vec::new()));
    let heard = asked.clone();
    let api = listens(dir.path(), 204, move |request| {
        heard.lock().unwrap().push(request);
        std::thread::sleep(budget * 3 / 2);
    });
    let node = DataDrive::default();
    let ready = |is_jailed| {
        let vm = Vm {
            api: &api,
            drive_id: "data",
            drive: &node,
            records: &NoRecords,
            held: &NotHeld,
            doubt: Doubt::new("/nonexistent/doubt", "none"),
            budget,
            is_jailed,
            at: &|_| {},
        };
        let mut pushes = 0;
        let ready = make_ready(&vm, "x", |_| {
            pushes += 1;
            Ok(())
        });
        (ready.is_ok(), pushes)
    };
    assert_eq!(ready(false), (true, 0));
    assert_eq!(ready(true), (false, 1));
    let asked = asked.lock().unwrap();
    assert!(asked.iter().all(|a| a.starts_with("GET / ")), "{asked:?}");
}

/// The line that names a slow part, that of a move that failed in it too.
#[test]
fn each_part_of_a_pause_is_timed() {
    let dir = tempfile::tempdir().unwrap();
    let (yes, _) = firecracker(dir.path(), 204);
    let node = DataDrive::default();
    let vm = Vm {
        api: &yes,
        drive_id: "data",
        drive: &node,
        records: &NoRecords,
        held: &NotHeld,
        doubt: Doubt::new("/nonexistent/doubt", "none"),
        budget: Duration::from_millis(100),
        is_jailed: false,
        at: &|_| {},
    };
    let parts = Parts::default();
    let devs = (Path::new("old"), Path::new("new"));
    let o = pause_to_move(&vm, devs, &parts, |go| {
        let slow = || std::thread::sleep(Duration::from_millis(300));
        parts.time("push", slow);
        go()
    });
    let o = o.unwrap();
    // Given up at the budget, on the device it was on, whatever the push still does.
    assert!(!o.committed && o.drive == pause::Drive::Old, "{o:?}");
    assert!(o.length < Duration::from_millis(250), "{o:?}");
    assert_eq!(o.resumed, Resumed::Yes);
    let said = parts.to_string();
    let names: Vec<_> = said
        .split(", ")
        .map(|p| p.split_once(' ').unwrap())
        .collect();
    let order: Vec<_> = names.iter().map(|p| p.0).collect();
    assert_eq!(order, ["pause", "push", "drive", "resume"], "{said}");
    assert!(names[1].1.parse::<f64>().unwrap() >= 300.0, "{said}");
}
