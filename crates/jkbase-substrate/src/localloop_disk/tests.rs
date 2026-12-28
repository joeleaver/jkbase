use super::*;
use crate::loops::tests::{Fake, moving};
use std::sync::atomic::Ordering::SeqCst;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jkb-loop-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn token(epoch: u64) -> FenceToken {
    FenceToken {
        scope: "disk".into(),
        epoch,
        holder: "node-a".into(),
        source_id: "src".into(),
    }
}

#[test]
fn read_holder_accepts_legacy_4line_format() {
    let p = LocalLoop::open(dir("legacy")).unwrap();
    // A holder written before pid_starttime existed: 4 lines, no start time.
    std::fs::write(p.holder_path("d"), b"1234\n7\nsrc\n/dev/loop3").unwrap();
    let h = p.read_holder("d").unwrap();
    assert_eq!(h.pid, 1234);
    assert_eq!(h.pid_starttime, 0); // UNKNOWN ⇒ PID-only liveness
    assert_eq!(h.epoch, 7);
    assert_eq!(h.source_id, "src");
    assert_eq!(h.loop_dev, "/dev/loop3");
    let _ = std::fs::remove_dir_all(&p.dir);
}

#[test]
fn invalid_ids_rejected() {
    assert!(validate_id("proj-1_2.dat").is_ok());
    assert!(validate_id("../escape").is_err());
    assert!(validate_id("a/b").is_err());
    assert!(validate_id("").is_err());
}

#[tokio::test]
async fn attach_refuses_while_prior_writer_is_alive() {
    let p = LocalLoop::open(dir("alive")).unwrap();
    // Pretend the disk image exists and is held by a LIVE process (ourselves).
    std::fs::write(p.img_path("d"), b"").unwrap();
    let me = std::process::id();
    p.write_holder(
        "d",
        &Holder {
            pid: me,
            pid_starttime: process_starttime(me).unwrap(),
            epoch: 1,
            source_id: "src".into(),
            loop_dev: "/dev/loopX".into(),
        },
    )
    .unwrap();
    // Must refuse BEFORE touching losetup — exclusivity gate.
    assert!(matches!(
        p.attach_rwo("d", &token(2)).await,
        Err(SubstrateError::RwoUnsafe { .. })
    ));
    let _ = std::fs::remove_dir_all(&p.dir);
}

#[tokio::test]
async fn set_writer_pid_refines_holder_and_honors_token() {
    let p = LocalLoop::open(dir("setpid")).unwrap();
    std::fs::write(p.img_path("d"), b"").unwrap();
    let me = std::process::id();
    p.write_holder(
        "d",
        &Holder {
            pid: me,
            pid_starttime: process_starttime(me).unwrap(),
            epoch: 7,
            source_id: "src".into(),
            loop_dev: "/dev/loopX".into(),
        },
    )
    .unwrap();
    // The current holder refines the writer pid to the (now-known) FC pid.
    p.set_writer_pid("d", &token(7), 4242).await.unwrap();
    assert_eq!(p.read_holder("d").unwrap().pid, 4242);
    // A superseded token can no longer refine — it has been fenced.
    assert!(matches!(
        p.set_writer_pid("d", &token(8), 99).await,
        Err(SubstrateError::Fenced { .. })
    ));
    assert_eq!(p.read_holder("d").unwrap().pid, 4242); // unchanged
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// A provider with `d` attached to a fake loop, its number free to move on, and its image.
fn pinned(tag: &str, keeps: bool) -> (LocalLoop, std::sync::Arc<Fake>, PathBuf) {
    let d = crate::loops::tests::dir(tag);
    let (loops, fake, img) = moving(&d, false);
    let mut p = LocalLoop::open(&d).unwrap();
    p.loops = loops.clone();
    let mut p = p.with_pins(Pins::new(loops, keeps));
    p.close_wait = Duration::from_millis(50);
    (p, fake, img)
}

async fn hold(p: &LocalLoop, img: &Path) {
    let dev = "/dev/loop-n";
    let pin = p.loops.pin(dev, img).await.unwrap();
    p.pins.hold("a", Path::new(dev), pin).unwrap();
}

/// The VM has its disk open. A trusted one's descriptor is enough from then on; the other could
/// close it and take whatever disk has the number next.
#[tokio::test]
async fn a_pin_is_kept_while_the_vm_runs() {
    for keeps in [false, true] {
        let (p, fake, img) = pinned(&format!("kept-{keeps}"), keeps);
        hold(&p, &img).await;
        // Stands in for the device: what counts is that this process has it open.
        let dev = p.dir.join("dev");
        let _open = std::fs::File::create(&dev).unwrap();
        let holder = Holder {
            pid: 1,
            pid_starttime: 0,
            epoch: 1,
            source_id: "src".into(),
            loop_dev: dev.to_str().unwrap().into(),
        };
        p.write_holder("a", &holder).unwrap();
        let me = std::process::id();
        p.set_writer_pid("a", &token(1), me).await.unwrap();
        fake.move_on();
        let now = fake.bound.lock().unwrap().clone().unwrap();
        assert_eq!(now, if keeps { img } else { fake.other.clone() });
        if keeps {
            p.close_pin("a").await.unwrap();
            fake.move_on();
            assert_eq!(*fake.bound.lock().unwrap(), Some(fake.other.clone()));
        }
        // A live VM's pages aren't waited for.
        assert_eq!(fake.written.load(SeqCst), usize::from(keeps));
        let _ = std::fs::remove_dir_all(&p.dir);
    }
}

/// While the pages hang, whoever asks is told so in time, also the second one, and the number
/// stays; afterwards it is closed, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_pin_that_hangs_is_not_taken_for_closed() {
    let (p, fake, img) = pinned("hangs", true);
    hold(&p, &img).await;
    let (hangs, go) = std::sync::mpsc::channel();
    let slow = std::thread::spawn({
        let fake = fake.clone();
        move || {
            let _pages = fake.pages.lock().unwrap();
            hangs.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
    go.recv().unwrap();
    for _ in 0..2 {
        let e = p.close_pin("a").await.unwrap_err();
        assert!(matches!(e, SubstrateError::DiskInUse { .. }), "{e}");
    }
    fake.move_on();
    assert_eq!(*fake.bound.lock().unwrap(), Some(img));
    slow.join().unwrap();
    p.unpin("a").await.unwrap();
    assert!(p.pins.is_empty());
    assert_eq!(fake.written.load(SeqCst), 1);
    fake.move_on();
    assert_eq!(*fake.bound.lock().unwrap(), Some(fake.other.clone()));
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// Its pages have no room on the host. Whoever closes it hears of it once, and it is closed.
#[tokio::test]
async fn pages_that_cant_be_written_are_reported() {
    let (p, fake, img) = pinned("full", true);
    hold(&p, &img).await;
    fake.full.store(true, SeqCst);
    let e = p.close_pin("a").await.unwrap_err();
    assert!(matches!(e, SubstrateError::Backend(_)), "{e}");
    fake.move_on();
    assert_eq!(*fake.bound.lock().unwrap(), Some(fake.other.clone()));
    p.close_pin("a").await.unwrap();
    let _ = std::fs::remove_dir_all(&p.dir);
}

#[tokio::test]
async fn adopt_writer_fails_closed_on_bad_identity_or_missing_disk() {
    let p = LocalLoop::open(dir("adopt-fc")).unwrap();
    // Missing disk ⇒ NotFound (before any identity check).
    assert!(matches!(
        p.adopt_writer("nope", &token(2), "/dev/loop9", 1234, 7)
            .await,
        Err(SubstrateError::NotFound(_))
    ));
    // Disk present, but a starttime of 0 (UNKNOWN) is rejected outright — re-adoption
    // never inherits the PID-only liveness fallback. Reached before any losetup.
    std::fs::write(p.img_path("d"), b"").unwrap();
    assert!(matches!(
        p.adopt_writer("d", &token(2), "/dev/loop9", std::process::id(), 0)
            .await,
        Err(SubstrateError::RwoUnsafe { .. })
    ));
    // A dead/implausible pid (with a non-zero claimed starttime) ⇒ RwoUnsafe, also
    // before any losetup (so this needs no root).
    assert!(matches!(
        p.adopt_writer("d", &token(2), "/dev/loop9", 4_000_000_000, 42)
            .await,
        Err(SubstrateError::RwoUnsafe { .. })
    ));
    let _ = std::fs::remove_dir_all(&p.dir);
}

#[tokio::test]
async fn attach_missing_disk_is_not_found() {
    let p = LocalLoop::open(dir("missing")).unwrap();
    assert!(matches!(
        p.attach_rwo("nope", &token(1)).await,
        Err(SubstrateError::NotFound(_))
    ));
    assert_eq!(p.caps(), Caps::NODE_LOCAL_RWO);
    assert_eq!(p.backend_name(), "localloop");
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// `ensure` grows an undersized disk's device and never shrinks it. Only mkfs on a regular
/// file is needed (no root, no loop device).
#[tokio::test]
async fn ensure_grows_never_shrinks() {
    let p = LocalLoop::open(dir("grow")).unwrap();
    let (m8, m16) = (8 * 1024 * 1024, 16 * 1024 * 1024);
    let len = || std::fs::metadata(p.img_path("d")).unwrap().len();
    assert_eq!(p.ensure("d", m8).await.unwrap(), Ensured::Created);
    assert_eq!(p.ensure("d", m8).await.unwrap(), Ensured::Unchanged);
    assert_eq!(p.ensure("d", m16).await.unwrap(), Ensured::Grown);
    assert_eq!(len(), m16);
    assert_eq!(
        p.ensure("d", m8).await.unwrap(),
        Ensured::Unchanged,
        "never shrinks"
    );
    assert_eq!(len(), m16);
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// `destroy` is idempotent (absent image ⇒ Ok) but must REPORT a failed unlink: project
/// teardown keeps a deleted id unregistrable until the tenant's image is really gone.
#[tokio::test]
async fn destroy_is_idempotent_but_reports_unlink_failure() {
    let p = LocalLoop::open(dir("destroy")).unwrap();
    p.destroy("never-made").await.unwrap();
    // A directory where the image should be: `remove_file` fails with a non-NotFound error.
    std::fs::create_dir_all(p.img_path("d")).unwrap();
    assert!(
        p.destroy("d").await.is_err(),
        "a failed unlink must not read as destroyed"
    );
    std::fs::remove_dir(p.img_path("d")).unwrap();
    p.destroy("d").await.unwrap();
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// Full ensure → attach → detach → destroy cycle. Needs root + losetup + mkfs,
/// so it's ignored by default. Run on a capable box with:
///   sudo -E cargo test -p jkbase-substrate --  --ignored loop_full_cycle
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4"]
async fn loop_full_cycle() {
    let p = LocalLoop::open(dir("cycle")).unwrap();
    p.ensure("d", 8 * 1024 * 1024).await.unwrap();
    let dev = p.attach_rwo("d", &token(1)).await.unwrap();
    assert!(dev.path.to_string_lossy().starts_with("/dev/loop"));
    // A second attach while we (a live PID) hold it must refuse.
    assert!(matches!(
        p.attach_rwo("d", &token(2)).await,
        Err(SubstrateError::RwoUnsafe { .. })
    ));
    p.detach("d").await.unwrap();
    // After detach a fresh attach succeeds (holder record cleared).
    let _dev2 = p.attach_rwo("d", &token(3)).await.unwrap();
    p.destroy("d").await.unwrap();
    assert!(!std::path::Path::new(&p.img_path("d")).exists());
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// An attach with no holder record, while the kernel still has a loop on the image, is refused
/// after the wait, and records nothing. Needs no root.
#[tokio::test]
async fn attach_is_refused_while_a_loop_is_bound() {
    let mut p = LocalLoop::open(dir("bound")).unwrap();
    let img = p.img_path("d");
    std::fs::write(&img, b"").unwrap();
    p.loops = crate::loops::tests::sys(&p.dir, &[("loop-held", &img.to_string_lossy())]);
    let got = p.attach_rwo("d", &token(1)).await;
    assert!(
        matches!(got, Err(SubstrateError::DiskInUse { .. })),
        "{got:?}"
    );
    assert!(p.read_holder("d").is_none());
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// A boot waits until the disk's last user has let go: one that still has the old loop open
/// after `detach` holds the attach back, and what it wrote is there afterwards. A loop that
/// nobody uses (a crash's) doesn't. Run as `loop_full_cycle`, with `attach_waits`.
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4"]
async fn attach_waits_for_the_last_user() {
    use std::os::unix::fs::FileExt;
    let p = LocalLoop::open(dir("last-user")).unwrap();
    p.ensure("d", 64 << 20).await.unwrap();
    let first = p.attach_rwo("d", &token(1)).await.unwrap().path;
    let user = std::fs::OpenOptions::new()
        .write(true)
        .open(&first)
        .unwrap();
    user.write_all_at(&[7; 32 << 20], 16 << 20).unwrap();
    p.detach("d").await.unwrap();
    let user = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(user);
    });
    let second = p.attach_rwo("d", &token(2)).await.unwrap().path;
    assert!(
        user.is_finished(),
        "attached while the last user had the disk"
    );
    assert_eq!(
        p.loops.bound_to(&p.img_path("d")).unwrap(),
        [second.to_string_lossy()]
    );
    let mut tail = [0; 4096];
    let disk = std::fs::File::open(&second).unwrap();
    disk.read_exact_at(&mut tail, (48 << 20) - 4096).unwrap();
    assert_eq!(tail, [7; 4096]);
    drop(disk);

    // A crash: the loop stays bound and nobody has it open; the record's process is gone.
    std::fs::remove_file(p.holder_path("d")).unwrap();
    let t = std::time::Instant::now();
    p.attach_rwo("d", &token(3)).await.unwrap();
    assert!(
        t.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(p.loops.bound_to(&p.img_path("d")).unwrap().len(), 1);
    p.destroy("d").await.unwrap();
    let _ = std::fs::remove_dir_all(&p.dir);
}

/// Opening the image for writing is what a copy of the disk watches for: an attach that doesn't
/// grow it must not. A read-only file shows it, except to root.
#[tokio::test]
async fn ensuring_a_disk_that_does_not_grow_never_opens_it_for_writing() {
    use std::os::unix::fs::PermissionsExt;
    let p = LocalLoop::open(dir("size-first")).unwrap();
    let img = p.img_path("d");
    std::fs::write(&img, [0u8; 4096]).unwrap();
    std::fs::set_permissions(&img, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&img).is_ok() {
        return; // root
    }
    assert_eq!(p.ensure("d", 4096).await.unwrap(), Ensured::Unchanged);
    assert_eq!(p.ensure("d", 1024).await.unwrap(), Ensured::Unchanged);
    assert!(p.ensure("d", 8192).await.is_err(), "growing does open it");
    let _ = std::fs::remove_dir_all(&p.dir);
}
