//! Servers that follow one another while an app's disk is being copied. Each is this test binary run
//! once more, so that it really exits or is killed; this process only watches: that the guest never
//! forgets a file it confirmed, and which Firecracker has which device open.
//!
//! With JKDM_OLD, a test binary of an earlier version that has a test `previous_server::a_server`
//! talking as [`a_server`] does, that version runs between every two servers of this one.

use super::super::real_vm::check;
use super::lab::{self, Lab, PHASES, Phase, fetch};
use super::*;
use crate::disk_moves::{Step, there};
use crate::{disk_recovery, disk_sweep, rootfs_cas};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How a server goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    /// SIGTERM with the flag that a new version is being installed.
    Upgrade,
    /// SIGTERM alone: the apps are put to sleep.
    Stop,
    Killed,
}

fn die() {
    // SAFETY: no pointers; it ends this process.
    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
}

/// The app's address, once told. A file, as a pipe would stay open in the Firecracker.
fn say(dir: &Path, line: &str) {
    let mut f = std::fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("said"))
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

/// One server. Not a test of its own.
#[test]
#[ignore = "run by the other tests here"]
fn a_server() {
    let var = |k: &str| std::env::var(k).ok();
    let (Some(dir), Some(id)) = (var("JKDM_DIR"), var("JKDM_ID")) else {
        return;
    };
    let named = |k: &str| var(k).unwrap();
    let phase = PHASES
        .into_iter()
        .find(|p| format!("{p:?}") == named("JKDM_PHASE"));
    let phase = phase.unwrap();
    let way = [Way::Upgrade, Way::Stop, Way::Killed].into_iter();
    let way = way
        .into_iter()
        .find(|w| format!("{w:?}") == named("JKDM_WAY"))
        .unwrap();

    let begun = Instant::now();
    let mut lab = Lab::open(PathBuf::from(dir), id);
    let _on = lab.rt.handle().clone();
    let p = lab.planes.clone();
    if !lab.img().exists() {
        lab.create();
    }
    // As main.rs begins.
    lab.rt.block_on(async {
        if p.platform.lock().await.vms.is_empty() {
            disk_recovery::settle(&p.platform).await;
            crate::adoption::adopt_or_reap_runtime_vms(&p.platform, &p.routing, &p.domains).await;
        }
        tokio::spawn(disk_sweep::run(p.platform.clone()));
    });
    let _ = std::fs::remove_file(crate::shutdown::upgrade_flag_path(&lab.dir));
    let adopted = lab.state() == Some(VmLifecycle::Running);
    if !adopted {
        wake(&lab);
    }
    let ip = lab.plat(|p| p.store.get_vm_allocation(&lab.id).unwrap().unwrap().ip);
    say(
        &lab.dir,
        &format!("up {ip} {adopted} {}", begun.elapsed().as_millis()),
    );
    // Nothing is left but the VM on the one loop its record names.
    let until = Instant::now() + Duration::from_secs(20);
    while !(lab.place.left().unwrap().is_empty()
        && lab.loops() == [lab.recorded().to_string_lossy()])
    {
        assert!(
            Instant::now() < until,
            "left: {:?}, {:?}",
            lab.place.left(),
            lab.loops()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!lab.on_live());
    say(&lab.dir, "clean");
    while !lab.dir.join("go").exists() {
        std::thread::sleep(Duration::from_millis(10));
    }

    let copy = lab.copy_at(phase);
    if phase == Phase::Returning {
        if way == Way::Killed {
            // The VM is paused.
            lab.at = |s| {
                if s == Step::Ready {
                    die();
                }
            };
        }
        let (lab, lock) = (&lab, lab.lock());
        std::thread::scope(|s| {
            let d = copy.d.as_ref().unwrap().upgrade().unwrap();
            s.spawn(move || lab.home(&lock, &d));
            leave(lab, way);
        });
    }
    leave(&lab, way);
}

/// By the server's own way out. The copier is at work until the end, and nothing is dropped in order.
fn leave(lab: &Lab, way: Way) {
    if way == Way::Killed {
        std::thread::sleep(Duration::from_millis(50));
        return die();
    }
    if way == Way::Upgrade {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
        let flag = crate::shutdown::upgrade_flag_path(&lab.dir);
        std::fs::write(flag, format!("{now}\n")).unwrap();
    }
    let p = lab.planes.clone();
    lab.rt.block_on(async {
        let going = tokio::spawn(crate::shutdown::shutdown_signal(
            p.platform,
            p.routing,
            p.shipper,
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        ));
        while !handles_sigterm() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        // SAFETY: no pointers.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
        going.await.unwrap();
    });
    std::process::exit(0);
}

fn handles_sigterm() -> bool {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let caught = status.lines().find_map(|l| l.strip_prefix("SigCgt:"));
    let caught = u64::from_str_radix(caught.unwrap().trim(), 16).unwrap();
    caught & 1 << (libc::SIGTERM - 1) != 0
}

/// What this process sees of the app, whichever server runs.
#[derive(Default)]
struct Seen {
    ended: AtomicBool,
    ip: Mutex<Option<String>>,
    /// The last number confirmed.
    heard: AtomicU64,
    /// The longest without an answer, in ms.
    silent: AtomicU64,
    wrong: Mutex<BTreeSet<String>>,
}

impl Seen {
    fn listen(&self) {
        let mut last = Instant::now();
        while !self.ended.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
            let Some(ip) = self.ip.lock().unwrap().clone() else {
                last = Instant::now();
                continue;
            };
            let Some(n) = fetch(&ip, "n").and_then(|n| n.parse().ok()) else {
                continue;
            };
            let before = self.heard.swap(n, SeqCst);
            if n < before {
                self.wrong(format!("{before} was confirmed, the disk has {n}"));
            }
            let silent = last.elapsed().as_millis() as u64;
            self.silent.fetch_max(silent, SeqCst);
            last = Instant::now();
        }
    }

    fn wrong(&self, what: String) {
        self.wrong.lock().unwrap().insert(what);
    }

    /// Never two Firecrackers that can write the disk, nor one that begins while another's loop is
    /// still bound, whose last pages may not be written yet.
    fn watch(&self, dir: &Path, id: &str) {
        // All there ever were: one that changes devices may have none for a moment.
        let mut had = BTreeSet::new();
        while !self.ended.load(SeqCst) {
            let mut have = BTreeMap::new();
            for (pid, _) in rootfs_cas::list_runtime_firecrackers(&dir.join("run")) {
                let open = writable(pid);
                if open.is_empty() {
                    continue;
                }
                if had.insert(pid) {
                    let bound = lab::loops(&lab::img(dir, id));
                    if bound.iter().any(|l| !open.contains(l)) && writable(pid) == open {
                        self.wrong(format!("{pid} began on {open:?} with {bound:?} bound"));
                    }
                }
                have.insert(pid, open);
            }
            if have.len() > 1 {
                self.wrong(format!("two writers: {have:?}"));
            }
            std::thread::sleep(Duration::from_millis(3));
        }
    }
}

/// The loop and dm devices that `pid` has open for writing.
fn writable(pid: u32) -> BTreeSet<String> {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return BTreeSet::new();
    };
    let open = fds.flatten().filter_map(|fd| {
        let to = std::fs::read_link(fd.path())
            .ok()?
            .to_string_lossy()
            .into_owned();
        let device = to.starts_with("/dev/loop") || to.starts_with("/dev/dm-");
        let info = format!("/proc/{pid}/fdinfo/{}", fd.file_name().to_string_lossy());
        let info = device.then(|| std::fs::read_to_string(info).ok())??;
        let flags = info.lines().find_map(|l| l.strip_prefix("flags:"))?.trim();
        let writes = i32::from_str_radix(flags, 8).ok()? & libc::O_ACCMODE != libc::O_RDONLY;
        writes.then_some(to)
    });
    open.collect()
}

struct Watched {
    dir: PathBuf,
    id: String,
    seen: Arc<Seen>,
    server: Option<Child>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.seen.ended.store(true, SeqCst);
        if let Some(mut s) = self.server.take() {
            let _ = s.kill();
            let _ = s.wait();
        }
        lab::clean(&self.dir, &self.id);
    }
}

impl Watched {
    fn start(&mut self, bin: &Path, test: &str, phase: Phase, way: Way) {
        for f in ["said", "go", "again"] {
            let _ = std::fs::remove_file(self.dir.join(f));
        }
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.dir.join("servers.log"))
            .unwrap();
        let server = Command::new(bin)
            .args(["--ignored", "--exact", "--nocapture", test])
            .env("JKDM_DIR", &self.dir)
            .env("JKDM_ID", &self.id)
            .env("JKDM_PHASE", format!("{phase:?}"))
            .env("JKDM_WAY", format!("{way:?}"))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn();
        self.server = Some(server.unwrap());
    }

    /// The rest of the line that begins with `word`.
    fn said(&mut self, word: &str) -> String {
        let until = Instant::now() + Duration::from_secs(100);
        loop {
            let said = std::fs::read_to_string(self.dir.join("said")).unwrap_or_default();
            if let Some(l) = said.lines().find_map(|l| l.strip_prefix(word)) {
                return l.trim().to_string();
            }
            let gone = self.server.as_mut().unwrap().try_wait().unwrap();
            assert!(
                gone.is_none() && Instant::now() < until,
                "no {word}: {gone:?}\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn log(&self) -> String {
        let log = std::fs::read(self.dir.join("servers.log")).unwrap_or_default();
        String::from_utf8_lossy(&log[log.len().saturating_sub(4000)..]).into_owned()
    }

    fn touch(&self, f: &str) {
        std::fs::write(self.dir.join(f), "").unwrap();
    }

    /// How long the server took to have the app up, and whether it went on with the same VM.
    fn up(&mut self) -> (bool, String) {
        let said = self.said("up ");
        let s: Vec<&str> = said.split(' ').collect();
        *self.seen.ip.lock().unwrap() = Some(s[0].to_string());
        (s[1] == "true", format!("{} ms", s[2]))
    }

    /// Until the guest has read back what it wrote before.
    fn assert_well(&self) {
        let more = self.seen.heard.load(SeqCst) + 25;
        let until = Instant::now() + Duration::from_secs(60);
        while self.seen.heard.load(SeqCst) < more {
            assert!(Instant::now() < until, "the guest is stuck\n{}", self.log());
            std::thread::sleep(Duration::from_millis(10));
        }
        let ip = self.seen.ip.lock().unwrap().clone().unwrap();
        assert_eq!(fetch(&ip, "bad").as_deref(), Some(""));
        assert_eq!(
            *self.seen.wrong.lock().unwrap(),
            BTreeSet::new(),
            "{}",
            self.log()
        );
    }

    fn gone(&mut self, way: Way) {
        let how = self.server.take().unwrap().wait().unwrap();
        let killed = (way == Way::Killed).then_some(libc::SIGKILL);
        assert_eq!(how.signal(), killed, "{way:?}: {how:?}\n{}", self.log());
        assert!(how.success() || killed.is_some(), "{}", self.log());
    }
}

/// The app is brought through `rounds` of one server that goes, and the next.
fn servers_in_turn(tag: &str, rounds: &[(Phase, Way)]) {
    const ME: &str = "disk_moves::onbox::ops::handover::a_server";
    let Some((dir, id)) = lab::make(tag) else {
        return;
    };
    let seen = Arc::new(Seen::default());
    let mut w = Watched {
        dir: dir.clone(),
        id: id.clone(),
        seen: seen.clone(),
        server: None,
    };
    let s = seen.clone();
    std::thread::spawn(move || s.listen());
    let (s, d, i) = (seen.clone(), dir.clone(), id.clone());
    std::thread::spawn(move || s.watch(&d, &i));
    let me = std::env::current_exe().unwrap();
    let old = std::env::var_os("JKDM_OLD").map(PathBuf::from);

    let mut before: Option<(Phase, Way)> = None;
    let last = (Phase::None, Way::Upgrade);
    for &(phase, way) in rounds.iter().chain([&last]) {
        w.start(&me, ME, phase, way);
        let (same, took) = w.up();
        w.said("clean");
        w.assert_well();
        let silent = seen.silent.swap(0, SeqCst);
        if let Some(b) = before {
            eprintln!("[ops] {b:?}, new: same VM {same}, up in {took}, silent {silent} ms");
            // The older server's VM isn't on a copy's device.
            let lives = old.is_some() || b.1 != Way::Stop;
            assert_eq!(same, lives, "{b:?}");
        }
        w.touch("go");
        w.gone(way);
        if way != Way::Killed {
            // An older server boots no app whose disk has these on it.
            let place = lab::place(&dir);
            for d in [place.live(&id), place.frozen(&id)] {
                assert!(
                    !place.devices().unwrap().contains(&d),
                    "{phase:?}: {d}\n{}",
                    w.log()
                );
            }
        }
        if let Some(old) = &old {
            w.start(old, "previous_server::a_server", phase, Way::Upgrade);
            let said = w.said("first ");
            if said.starts_with("refused") {
                eprintln!("[ops] {:?}, old: {said}", (phase, way));
                assert_eq!(way, Way::Killed, "{phase:?}\n{}", w.log());
                by_hand(&id);
                w.touch("again");
            }
            let (same, took) = w.up();
            w.assert_well();
            let silent = seen.silent.swap(0, SeqCst);
            eprintln!(
                "[ops] {:?}, old: same VM {same}, up in {took}, silent {silent} ms",
                (phase, way)
            );
            // The older version's own stop and boot of the app.
            w.touch("go");
            let again = w.said("restarted ");
            if again != "ok" {
                eprintln!("[ops] {:?}, old, restart: {again}", (phase, way));
                assert_eq!(way, Way::Killed, "{phase:?}\n{}", w.log());
                by_hand(&id);
            }
            w.touch("again");
            w.said("done");
            w.assert_well();
            w.gone(Way::Upgrade);
            seen.silent.store(0, SeqCst);
        }
        before = Some((phase, way));
    }
    // The disk itself, once nobody has it.
    *seen.ip.lock().unwrap() = None;
    let heard = seen.heard.load(SeqCst) as usize;
    for (pid, _) in rootfs_cas::list_runtime_firecrackers(&dir.join("run")) {
        // SAFETY: no pointers; it is ours, by its socket's path.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    let until = Instant::now() + Duration::from_secs(10);
    while !lab::loops(&lab::img(&dir, &id)).is_empty() {
        assert!(Instant::now() < until, "a loop is left");
        // One that a boot bound doesn't go by itself, as a copy's does.
        for l in lab::loops(&lab::img(&dir, &id)) {
            sh(&format!("losetup -d {l}"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    check(&lab::img(&dir, &id), heard);
}

/// What an operator does whose older server refuses the disk (docs/disk-backups-design.md).
fn by_hand(id: &str) {
    for role in ["frozen", "live"] {
        let out = sh(&format!(
            "dmsetup remove --retry '{}{role}:{id}'",
            crate::disk_moves::onbox::prefix()
        ));
        eprintln!("[ops] by hand: {role}: {}", out.trim());
    }
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn the_next_server_after_an_upgrade() {
    servers_in_turn("next", &PHASES.map(|p| (p, Way::Upgrade)));
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn the_next_server_after_a_kill() {
    servers_in_turn("kill9", &PHASES.map(|p| (p, Way::Killed)));
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn the_next_server_after_a_stop() {
    servers_in_turn(
        "halt",
        &[Phase::Built, Phase::Moved].map(|p| (p, Way::Stop)),
    );
}

/// Which Firecracker dies, and how many µs after the step.
static VICTIM: AtomicU32 = AtomicU32::new(0);
static AFTER: AtomicU64 = AtomicU64::new(0);

/// Loop A is unbound, or loop B taken, while the Firecracker that used it is dying: the app boots anew
/// with everything confirmed.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_firecracker_that_dies_in_a_move() {
    let Some(mut lab) = Lab::new("dies") else {
        return;
    };
    lab.at = |s| {
        if s == Step::Moved {
            let pid = VICTIM.swap(0, SeqCst) as i32;
            if pid != 0 {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_micros(AFTER.load(SeqCst)));
                    // SAFETY: no pointers; it is this test's.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                });
            }
        }
    };
    for round in 0..24 {
        let copies = lab.copies();
        let on_way_back = round % 3 == 2;
        let copy = lab.copy_at(match on_way_back {
            true => Phase::Dropped,
            false => Phase::Built,
        });
        let (boot, heard) = (lab.get("boot"), lab.confirmed());
        AFTER.store(
            [0, 100, 300, 600, 1000, 1500, 2500, 5000][round / 3],
            SeqCst,
        );
        VICTIM.store(lab.fc().unwrap().pid, SeqCst);
        let lock = lab.lock();
        let d = copy.d.as_ref().unwrap().upgrade().unwrap();
        let from = lab.recorded();
        let moved = lab.with_vm(|vm| match on_way_back {
            true => crate::disk_moves::back(&lock, &d, vm),
            false => there(&lock, &d, &from, vm),
        });
        drop(d);
        if VICTIM.swap(0, SeqCst) != 0 {
            // The step never came: a push that took too long.
            eprintln!("[ops] dies {round}: no move: {:?}", moved.error);
        }
        let begun = Instant::now();
        while lab
            .fc()
            .is_some_and(|f| crate::adoption::proc_alive_at(f.pid, f.starttime))
            && begun.elapsed() < Duration::from_secs(1)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        let vm = lab.plat(|p| take_running(p, &lock));
        lab.rt
            .block_on(force_stop_and_cleanup(&lock, &lab.planes.platform, vm));
        drop(lock);
        let judged = lab.judge(&copy);
        let woke = timed(|| wake(&lab));
        assert!(!lab.assert_up(&boot, heard), "{round}: it lives");
        let on = moved.on;
        eprintln!("[ops] dies {round}, back {on_way_back}: {on:?}, boot {woke} ms, copy {judged}");
        drop(copy);
        lab.finish();
        assert!(copies.left().unwrap().is_empty());
        lab.assert_up(&boot, heard);
    }
}
