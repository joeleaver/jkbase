//! On-box: a start on a disk that stalls, and a VM that doesn't resume after its way back. With a
//! stand-in for Firecracker; run as `disk_moves/onbox.rs` says, with the filter `disk_sweep`.

use super::*;
use crate::disk_moves::onbox::prefix;
use crate::disk_moves::onbox::real_vm::sh;
use crate::disk_recovery::onbox::{adopt, disks, record, server};
use crate::disk_recovery::tests::Fc;
use crate::disk_recovery::{loop_of, settle};
use crate::handoff;
use jkbase_substrate::DataDiskProvider;
use jkbase_substrate::disk_copy::{Cancel, Prepared, has_open};
use std::path::Path;
use std::process::{Child, Command};

/// A small file system of its own, so that nothing else stalls with it.
struct Fs {
    dir: PathBuf,
    /// Thaws it, whatever becomes of the test.
    watchdog: Option<Child>,
}

impl Fs {
    fn new(tag: &str) -> Self {
        let name = format!("{}{tag}-{}", prefix(), std::process::id());
        let dir = PathBuf::from("/var/tmp").join(name);
        std::fs::create_dir(&dir).unwrap();
        let fs = Self {
            dir,
            watchdog: None,
        };
        let d = fs.dir.display();
        let made = sh(&format!(
            "truncate -s 64M {d}/fs && mkfs.ext4 -q -F {d}/fs && mkdir {d}/m && mount -o loop {d}/fs {d}/m && echo made"
        ));
        assert!(made.contains("made"), "{made}");
        fs
    }

    fn m(&self) -> PathBuf {
        self.dir.join("m")
    }

    fn stall(&mut self) {
        let m = self.m().display().to_string();
        let thaw = format!("sleep 40; fsfreeze -u {m}");
        let dog = Command::new("sh").args(["-c", &thaw]).spawn().unwrap();
        self.watchdog = Some(dog);
        let froze = Command::new("fsfreeze").args(["-f", &m]).status().unwrap();
        assert!(froze.success());
    }

    fn go_on(&mut self) {
        if let Some(mut dog) = self.watchdog.take() {
            sh(&format!("fsfreeze -u {}", self.m().display()));
            let _ = dog.kill();
            let _ = dog.wait();
        }
    }
}

impl Drop for Fs {
    fn drop(&mut self) {
        self.go_on();
        let (d, mine) = (self.dir.display(), std::process::id());
        sh(&format!(
            "for x in $(dmsetup ls | cut -f1 | grep '^{}.*-{mine}$'); do dmsetup remove --retry $x; done; \
             for l in $(losetup -n -O NAME,BACK-FILE | grep {d}/m/ | cut -d' ' -f1); do losetup -d $l; done; \
             for i in 1 2 3 4 5; do umount {d}/m && break; sleep 0.5; done",
            prefix()
        ));
        let _ = std::fs::remove_dir(self.m());
        let _ = std::fs::remove_file(self.dir.join("fs"));
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// An image on a loop of its own.
fn disk(m: &Path, tag: &str) -> (String, PathBuf) {
    let id = format!("{}{tag}-{}", prefix(), std::process::id());
    let img = m.join(format!("{id}.img"));
    std::fs::write(&img, vec![0u8; 1 << 20]).unwrap();
    (id, img)
}

/// A VM that is on the live device of a copy whose server died.
fn on_live(m: &Path, tag: &str, state: &str, stuck: bool) -> (String, Fc) {
    let (id, img) = disk(m, tag);
    let copies = disks(m).copies_of("app").unwrap().clone();
    let d = Prepared::new(copies.place(), &id, &img, &Cancel::default()).unwrap();
    let d = d.build().unwrap();
    let run = m.join("run");
    let fc = Fc::start(
        &run.join(&id).join("firecracker.sock"),
        d.node(),
        state,
        stuck,
    );
    let rec = record(&id, fc.pid, fc.starttime, d.loop_dev());
    handoff::write(&run, &id, &rec).unwrap();
    // The live device is in use, so it stays.
    drop(d);
    (id, fc)
}

fn mark(fc: &Fc) -> PathBuf {
    format!("/run/jkbase-disk-write-lost-{}-{}", fc.pid, fc.starttime).into()
}

/// Every write to the disk hangs. An app that no copy touched isn't even asked, and one that a copy
/// left paused on its live device runs again; neither is stopped, and the sweep does the rest.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_start_on_a_stalled_disk_stops_nobody() {
    let mut fs = Fs::new("stall");
    let m = fs.m();
    let run = m.join("run");
    let (plain, img) = disk(&m, "plain");
    let on = PathBuf::from(sh(&format!("losetup --find --show {}", img.display())).trim());
    let sock = run.join(&plain).join("firecracker.sock");
    let mut never = Fc::start(&sock, &on, "Running", false);
    let rec = record(&plain, never.pid, never.starttime, &on);
    handoff::write(&run, &plain, &rec).unwrap();
    let (copied, mut fc) = on_live(&m, "copied", "Paused", false);
    let before = std::fs::metadata(handoff::path(&run, &plain)).unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let platform = server(&m);
    fs.stall();
    let begun = Instant::now();
    rt.block_on(settle(&platform));
    let took = begun.elapsed();
    let of = |id: &str, fc: &Fc| {
        let disks = rt.block_on(async { platform.lock().await.data_disk.clone() });
        let rec = handoff::read_strict(&run, id).unwrap();
        let on = loop_of(disks.as_ref(), id, fc.pid, rec.loop_dev.as_ref().unwrap());
        (on, rec.loop_dev.unwrap())
    };
    let (found, named) = of(&plain, &never);
    assert_eq!(found, named);
    let (found, named) = of(&copied, &fc);
    assert_eq!(found, named);
    let looked = begun.elapsed();
    fs.go_on();
    assert!(took < Duration::from_secs(3), "the start took {took:?}");
    assert!(looked < Duration::from_secs(4), "{looked:?}");
    assert!(never.runs() && fc.runs());
    assert_eq!(never.heard(), Vec::<String>::new());
    let after = std::fs::metadata(handoff::path(&run, &plain)).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(before.ino(), after.ino(), "written anew");
    assert!(fc.heard().iter().any(|l| l.contains("Resumed")));

    rt.block_on(async {
        adopt(&platform, &plain).await;
        adopt(&platform, &copied).await;
        let site = Site::of(&platform, "app").await.unwrap();
        sweep_disk(&platform, &site, &copied).await.unwrap();
        assert_eq!(site.copies.with_devices().unwrap(), Vec::<String>::new());
    });
    assert!(has_open(fc.pid, Path::new(&named)).unwrap());
    assert!(!mark(&fc).exists());
}

/// It is moved, and then doesn't run: the sweep doesn't leave it so.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_vm_that_does_not_resume_after_its_way_back_is_not_left_paused() {
    let fs = Fs::new("lost");
    let (id, mut fc) = on_live(&fs.m(), "lost", "Running", true);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let platform = server(&fs.m());
    rt.block_on(async {
        settle(&platform).await;
        adopt(&platform, &id).await;
        let site = Site::of(&platform, "app").await.unwrap();
        // Whether it counts as done: the VM may be dead by then.
        let _ = sweep_disk(&platform, &site, &id).await;
    });
    let until = Instant::now() + Duration::from_secs(5);
    while fc.runs() {
        assert!(Instant::now() < until, "left paused: {:?}", fc.heard());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Firecracker answers nothing for longer than the start asks it. It runs again by the time it is
/// adopted, so it is taken where it is.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_vm_that_answers_late_is_adopted_on_its_live_device() {
    let fs = Fs::new("late");
    let (id, mut fc) = on_live(&fs.m(), "late", "Running", false);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let platform = server(&fs.m());
    fc.hang(true);
    let begun = Instant::now();
    rt.block_on(settle(&platform));
    let took = begun.elapsed();
    fc.hang(false);
    assert!(took > pause::ANSWER_WAIT, "it did answer: {took:?}");
    rt.block_on(async {
        adopt(&platform, &id).await;
        let site = Site::of(&platform, "app").await.unwrap();
        sweep_disk(&platform, &site, &id).await.unwrap();
        assert_eq!(site.copies.with_devices().unwrap(), Vec::<String>::new());
    });
    assert!(fc.runs());
}

/// A planned exit while a reader has the frozen device open and doesn't read: the VM is back on a loop
/// at once, and only the reader's device stays, which holds nothing.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn an_idle_reader_does_not_hold_up_a_planned_exit() {
    let fs = Fs::new("leave");
    let m = fs.m();
    let run = m.join("run");
    let (id, img) = disk(&m, "leave");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let platform = server(&m);
    let site = rt.block_on(Site::of(&platform, "app")).unwrap();
    let _at_work = site.copies.prepare(&id).unwrap();
    let d = site.copies.build(&id).unwrap().upgrade().unwrap();
    let sock = run.join(&id).join("firecracker.sock");
    let mut fc = Fc::start(&sock, d.node(), "Running", false);
    let rec = record(&id, fc.pid, fc.starttime, d.loop_dev());
    handoff::write(&run, &id, &rec).unwrap();
    d.committed();
    let reader = d.open_frozen().unwrap();
    let on = d.loop_dev().to_path_buf();
    drop(d);
    rt.block_on(adopt(&platform, &id));

    let begun = Instant::now();
    rt.block_on(crate::disk_leave::end_copies(&platform));
    let took = begun.elapsed();
    let place = site.copies.place();
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert_eq!(place.devices().unwrap(), [place.frozen(&id)]);
    assert!(fc.runs() && has_open(fc.pid, &on).unwrap());
    let bound = sh(&format!("losetup -n -O NAME -j {}", img.display()));
    assert_eq!(Path::new(bound.trim()), on, "a loop besides the VM's");

    drop(reader);
    rt.block_on(sweep_disk(&platform, &site, &id)).unwrap();
    assert_eq!(place.devices().unwrap(), Vec::<String>::new());
}

/// An adopted VM that dies while it is copied, and is still in the server's books: its copy goes all
/// the same, whether or not somebody has reaped it, and is in no other's way.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn what_is_left_of_a_dead_vms_copy_goes() {
    for reaped in [true, false] {
        let fs = Fs::new("dead");
        let m = fs.m();
        let run = m.join("run");
        let (id, _) = disk(&m, "dead");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let platform = server(&m);
        let site = rt.block_on(Site::of(&platform, "app")).unwrap();
        let at_work = site.copies.prepare(&id).unwrap();
        let d = site.copies.build(&id).unwrap().upgrade().unwrap();
        let sock = run.join(&id).join("firecracker.sock");
        let mut fc = Fc::start(&sock, d.node(), "Running", false);
        let rec = record(&id, fc.pid, fc.starttime, d.loop_dev());
        handoff::write(&run, &id, &rec).unwrap();
        d.committed();
        drop(d);
        rt.block_on(adopt(&platform, &id));
        let place = site.copies.place();
        assert_eq!(place.with_area().unwrap(), Some(id.clone()));

        // SAFETY: no pointers; the child is ours and not reaped yet.
        assert_eq!(unsafe { libc::kill(fc.pid as i32, libc::SIGKILL) }, 0);
        let stat = format!("/proc/{}/stat", fc.pid);
        while !std::fs::read_to_string(&stat).unwrap().contains(") Z ") {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!reaped || !fc.runs());
        site.copies.done(&id, at_work);
        rt.block_on(sweep_disk(&platform, &site, &id)).unwrap();
        assert!(site.copies.is_clear(&id).unwrap(), "reaped: {reaped}");
        assert_eq!(place.with_area().unwrap(), None);
    }
}
