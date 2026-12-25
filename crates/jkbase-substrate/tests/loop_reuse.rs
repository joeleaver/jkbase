//! Loop numbers that move between disks, against the real kernel: each disk keeps its own loop. Needs
//! root and hands loop numbers around: run it in a throwaway VM, not where others attach loops, one
//! test at a time (`--ignored --test-threads=1`).

use jkbase_substrate::{DataDiskProvider, FenceToken, LocalLoop};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

const SIZE: u64 = 8 << 20;

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("jkb-reuse-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn token() -> FenceToken {
    FenceToken {
        scope: "disk".into(),
        epoch: 1,
        holder: "node-a".into(),
        source_id: "src".into(),
    }
}

fn losetup(args: &[&str]) -> String {
    let out = Command::new("losetup").args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The file `dev` is bound to, by the kernel's name; empty if none.
fn backing(dev: &str) -> String {
    let name = dev.strip_prefix("/dev/").unwrap();
    std::fs::read_to_string(format!("/sys/block/{name}/loop/backing_file"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Wait until `dev` is bound to nothing; what it is still bound to after 10 s. udev looks into a loop
/// whenever one changes, and while it has the loop open the kernel puts the unbinding off.
fn freed(dev: &str) -> String {
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let is = backing(dev);
        if is.is_empty() || Instant::now() > until {
            return is;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the kernel has been asked to unbind `dev`, now or when its last user closes it.
fn unbinding(dev: &str) -> bool {
    let name = dev.strip_prefix("/dev/").unwrap();
    let flag = std::fs::read_to_string(format!("/sys/block/{name}/loop/autoclear"));
    flag.map_or(true, |f| f.trim() != "0")
}

fn image(d: &Path, name: &str) -> String {
    let path = std::fs::canonicalize(d)
        .unwrap()
        .join(format!("{name}.img"));
    std::fs::File::create(&path).unwrap().set_len(SIZE).unwrap();
    path.to_str().unwrap().to_string()
}

/// The image of the provider's disk `id`.
fn img(d: &Path, id: &str) -> String {
    let disks = std::fs::canonicalize(d).unwrap().join("disks");
    disks
        .join(format!("{id}.img"))
        .to_str()
        .unwrap()
        .to_string()
}

/// Run `losetup` as `script` until dropped. In it, `real` is the true one, and `give DEV FILE` frees
/// the number and binds it to FILE, trying for 5 s: udev may have the loop open.
struct Shim(String);

impl Shim {
    fn new(d: &Path, script: &str) -> Self {
        let path = std::env::var("PATH").unwrap();
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v losetup"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let bin = d.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let file = bin.join("losetup");
        let body = format!(
            "#!/bin/sh\nreal() {{ {} \"$@\"; }}\n\
             give() {{ real -d $1; for i in $(seq 500); do real $1 $2 && return; sleep 0.01; done; \
             return 1; }} 2>/dev/null\n{script}\n",
            real.trim()
        );
        std::fs::write(&file, body).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: the tests here run one at a time, and no other thread reads the environment now.
        unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };
        Self(path)
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { std::env::set_var("PATH", &self.0) };
    }
}

/// A detach leaves a number alone that has become another disk's. (The number moves only if the
/// detach runs `losetup -d`; `loops.rs` tests the one by descriptor.)
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4, in a throwaway VM"]
async fn detach_leaves_another_disks_loop_alone() {
    let d = dir("detach");
    let p = LocalLoop::open(d.join("disks")).unwrap();
    p.ensure("a", SIZE).await.unwrap();
    let (other, moved) = (image(&d, "other"), d.join("moved"));
    let dev = p.attach_rwo("a", &token()).await.unwrap().path;
    let dev = dev.to_str().unwrap();
    let shim = Shim::new(
        &d,
        &format!(
            "[ \"$1\" = -d ] && {{ give {dev} {other} && touch {}; }}\nreal \"$@\"",
            moved.display()
        ),
    );
    p.detach("a").await.unwrap();
    drop(shim);
    if moved.exists() {
        assert_eq!(backing(dev), other, "unbound another disk's loop");
        assert!(!unbinding(dev), "asked to unbind another disk's loop");
    } else {
        assert_eq!(freed(dev), "", "still bound");
    }
    losetup(&["-d", dev]);
    let _ = std::fs::remove_dir_all(&d);
}

/// An attach returns this disk's loop or an error, also if the number moves as `losetup` ends.
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4, in a throwaway VM"]
async fn attach_returns_only_this_disks_loop() {
    let d = dir("attach");
    let p = LocalLoop::open(d.join("disks")).unwrap();
    p.ensure("a", SIZE).await.unwrap();
    let other = image(&d, "other");
    let shim = Shim::new(
        &d,
        &format!("dev=$(real \"$@\"); give $dev {other}; echo $dev"),
    );
    let got = p.attach_rwo("a", &token()).await;
    drop(shim);
    if let Ok(dev) = got {
        let is = backing(dev.path.to_str().unwrap());
        assert_eq!(is, img(&d, "a"), "returned another disk's loop");
    }
    let moved = losetup(&["-n", "-O", "NAME", "-j", &other]);
    assert_ne!(moved, "", "the number never moved");
    for dev in moved.lines() {
        losetup(&["-d", dev]);
    }
    let _ = std::fs::remove_dir_all(&d);
}

/// From the attach until the VM has let go the number stays this disk's, also if asked to unbind.
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4, in a throwaway VM"]
async fn the_number_stays_until_the_vm_has_let_go() {
    let d = dir("pin");
    let p = LocalLoop::open(d.join("disks")).unwrap();
    p.ensure("a", SIZE).await.unwrap();
    let other = image(&d, "other");
    let dev = p.attach_rwo("a", &token()).await.unwrap().path;
    let dev = dev.to_str().unwrap();
    // Keeps trying for a second: udev, too, may hold the number for a moment.
    let reassign = || {
        losetup(&["-d", dev]);
        for _ in 0..100 {
            losetup(&[dev, &other]);
            if backing(dev) == other {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        backing(dev)
    };
    assert_eq!(reassign(), img(&d, "a"), "before the VM opened it");
    let vm = std::fs::File::open(dev).unwrap();
    p.set_writer_pid("a", &token(), std::process::id())
        .await
        .unwrap();
    assert_eq!(reassign(), img(&d, "a"), "while the VM has it");
    drop(vm);
    p.detach("a").await.unwrap();
    assert_eq!(freed(dev), "", "still bound");
    let _ = std::fs::remove_dir_all(&d);
}

/// When this process started, as the kernel has it.
fn since() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let after_name = stat.rsplit(')').next().unwrap();
    after_name
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap()
}

/// A VM that has turned on its host unbinds the loop through its own descriptor, closes it and waits
/// for another disk to get the number. It doesn't as long as the pin is kept, nor after an adoption by
/// the next server; closing the pin frees it, with all that was written on the image.
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4, in a throwaway VM"]
async fn a_kept_pin_holds_the_number_against_the_vm() {
    let d = dir("kept");
    let open = || LocalLoop::open(d.join("disks")).unwrap().keeping_pins();
    let mut p = open();
    p.ensure("a", SIZE).await.unwrap();
    let other = image(&d, "other");
    let dev = p.attach_rwo("a", &token()).await.unwrap().path;
    let dev = dev.to_str().unwrap();
    let me = std::process::id();
    let device = || {
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(true).open(dev).unwrap()
    };
    let mut vm = device();
    p.set_writer_pid("a", &token(), me).await.unwrap();
    for (at, adopted) in [(0, false), (4096, true)] {
        if adopted {
            drop(p); // with its pin: the server is gone, the VM isn't
            p = open();
            let t = token();
            let adopted = p.adopt_writer("a", &t, dev, me, since());
            adopted.await.unwrap();
        }
        vm.write_all_at(&[7; 4096], (4 << 20) + at).unwrap();
        // SAFETY: LOOP_CLR_FD takes no argument, and the descriptor is open.
        let asked = unsafe { libc::ioctl(vm.as_raw_fd(), 0x4C01) };
        println!("adopted {adopted}: LOOP_CLR_FD {asked}");
        drop(vm);
        for _ in 0..100 {
            losetup(&[dev, &other]);
            assert_eq!(backing(dev), img(&d, "a"), "adopted {adopted}: it moved");
            std::thread::sleep(Duration::from_millis(5));
        }
        vm = device();
    }
    drop(vm);
    p.close_pin("a").await.unwrap();
    p.detach("a").await.unwrap();
    assert_eq!(freed(dev), "", "still bound");
    let mut wrote = [0; 8192];
    let image = std::fs::File::open(img(&d, "a")).unwrap();
    image.read_exact_at(&mut wrote, 4 << 20).unwrap();
    assert!(wrote.iter().all(|b| *b == 7), "not on the image");
    let _ = std::fs::remove_dir_all(&d);
}

/// A deleted project's image leaves no loop behind.
#[tokio::test]
#[ignore = "needs root + losetup + mkfs.ext4, in a throwaway VM"]
async fn a_deleted_images_loop_goes_too() {
    let d = dir("deleted");
    let p = LocalLoop::open(d.join("disks")).unwrap();
    p.ensure("a", SIZE).await.unwrap();
    let dev = p.attach_rwo("a", &token()).await.unwrap().path;
    std::fs::remove_file(img(&d, "a")).unwrap();
    p.detach("a").await.unwrap();
    let left = freed(dev.to_str().unwrap());
    losetup(&["-d", dev.to_str().unwrap()]);
    assert_eq!(left, "", "still bound");
    let _ = std::fs::remove_dir_all(&d);
}

/// Eight projects boot and stop, each stop detaching twice at once (the stop itself and a dropped
/// boot's clean-up). Whatever a boot was given must be its own disk when its VM opens it.
/// `LOOP_STRESS_SECS`: 10 unless set, at most 60.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs root + losetup + mkfs.ext4, in a throwaway VM"]
async fn stress() {
    let secs = std::env::var("LOOP_STRESS_SECS")
        .ok()
        .and_then(|s| s.parse().ok());
    let until = Instant::now() + Duration::from_secs(secs.unwrap_or(10).min(60));
    let d = dir("stress");
    let p = Arc::new(LocalLoop::open(d.join("disks")).unwrap());
    let counts: Arc<[AtomicUsize; 3]> = Arc::default();
    let mut projects = Vec::new();
    for n in 0..8 {
        let (p, id) = (p.clone(), format!("p{n}"));
        let (img, counts) = (img(&d, &id), counts.clone());
        p.ensure(&id, SIZE).await.unwrap();
        projects.push(tokio::spawn(async move {
            let [rounds, refused, wrong] = &*counts;
            while Instant::now() < until {
                rounds.fetch_add(1, SeqCst);
                match p.attach_rwo(&id, &token()).await {
                    Ok(dev) => {
                        // A VM takes a while to start.
                        tokio::time::sleep(Duration::from_millis(2)).await;
                        let vm = std::fs::File::open(&dev.path);
                        if vm.is_err() || backing(dev.path.to_str().unwrap()) != img {
                            wrong.fetch_add(1, SeqCst);
                        }
                    }
                    Err(e) => {
                        eprintln!("{id}: {e}");
                        refused.fetch_add(1, SeqCst);
                    }
                }
                let (a, b) = tokio::join!(
                    tokio::spawn({
                        let (p, id) = (p.clone(), id.clone());
                        async move { p.detach(&id).await }
                    }),
                    p.detach(&id)
                );
                a.unwrap().unwrap();
                b.unwrap();
            }
        }));
    }
    for project in projects {
        project.await.unwrap();
    }
    let [rounds, refused, wrong] = &*counts;
    let (rounds, refused, wrong) = (
        rounds.load(SeqCst),
        refused.load(SeqCst),
        wrong.load(SeqCst),
    );
    println!("stress: {rounds} rounds, {refused} refused, {wrong} with a loop not their own");
    let _ = std::fs::remove_dir_all(&d);
    assert_eq!((refused, wrong), (0, 0), "of {rounds} rounds");
}
