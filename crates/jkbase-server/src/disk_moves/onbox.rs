//! On-box: the moves on real loops and dm devices, under a writer that never stops. Small files in
//! /var/tmp, everything named `jkdm-…` or as JKDM_PREFIX says, and removed also when a test fails.
//!
//!   cargo test -p jkbase-server --no-run
//!   sudo env JKB_DATA=/abs/.firecracker JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
//!       timeout -k 5 600 <test-bin> --ignored --nocapture --test-threads 1 disk_moves
//!
//! Most use a stand-in for Firecracker ([`Guest`]), which knows at each pause what every block must
//! hold; `real_vm` needs the two variables and KVM. A guest whose writes stop fails its test and leaves
//! `/var/tmp/<prefix>silent-…`: its console, and what it and the machine were at. The panic names it.
//! That takes up to 210 s, which the timeout has room for. A jailed VM's disk that isn't right at the end
//! leaves `/var/tmp/<prefix>end-…`: up to three sparse copies of 256 MiB, and what was found in each.

mod guest;
mod ops;
pub(crate) mod real_vm;

use super::*;
use crate::vm_lock::VmLocks;
use guest::{Guest, MB};
use jkbase_substrate::SubstrateError;
use jkbase_substrate::disk_copy::{Cancel, Place, Prepared};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

/// What every name here starts with, so that two runs at once don't meet.
pub(crate) fn prefix() -> &'static str {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var("JKDM_PREFIX").unwrap_or_else(|_| "jkdm-".into()))
}

/// A directory with an image; its devices and loops go with it.
pub(crate) struct Scratch {
    pub dir: PathBuf,
    pub img: PathBuf,
    pub id: String,
    pub place: Place,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let id = format!("{}{tag}-{}", prefix(), std::process::id());
        let dir = PathBuf::from("/var/tmp").join(&id);
        std::fs::create_dir(&dir).unwrap();
        Self {
            img: dir.join(format!("{id}.img")),
            place: Place {
                prefix: prefix(),
                ..Place::new(dir.join("areas"))
            },
            dir,
            id,
        }
    }

    fn devices(&self) -> CopyDevices {
        Prepared::new(&self.place, &self.id, &self.img, &Cancel::default())
            .unwrap()
            .build()
            .unwrap()
    }

    /// Remove the devices, and with them the loop nobody runs on.
    fn free(&self, d: CopyDevices) {
        d.remove().unwrap();
        drop(d);
        self.one_loop_left();
    }

    /// Wait until the image's other loop has gone by itself: udev may be looking at it.
    fn one_loop_left(&self) {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            let out = std::process::Command::new("losetup")
                .args(["-n", "-O", "NAME", "-j"])
                .arg(&self.img)
                .output()
                .unwrap();
            if out.stdout.iter().filter(|b| **b == b'\n').count() == 1 {
                return;
            }
            assert!(Instant::now() < until, "a loop is left");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let script = r#"for d in "$1" "$2"; do dmsetup info "$d" >/dev/null 2>&1 && dmsetup remove --retry "$d"; done
            for l in $(losetup -n -O NAME -j "$0"); do losetup -d "$l"; done"#;
        let _ = std::process::Command::new("sh")
            .args(["-c", script])
            .arg(&self.img)
            .args([self.place.frozen(&self.id), self.place.live(&self.id)])
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn losetup(img: &Path) -> PathBuf {
    let out = std::process::Command::new("losetup")
        .args(["--find", "--show"])
        .arg(img)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().into()
}

/// What the records were told, in order.
#[derive(Default)]
pub(super) struct Told(pub Mutex<Vec<PathBuf>>);

impl Records for Told {
    fn name(&self, dev: &Path) -> Result<()> {
        self.0.lock().unwrap().push(dev.to_path_buf());
        Ok(())
    }
}

impl Told {
    fn last(&self) -> Option<PathBuf> {
        self.0.lock().unwrap().last().cloned()
    }
}

/// The frozen device, read as the copier reads it.
pub(crate) fn read_frozen(d: &CopyDevices, bytes: usize) -> Vec<u8> {
    let f = d.open_frozen().unwrap();
    let mut buf = vec![0u8; MB + 4096];
    let skip = buf.as_ptr().align_offset(4096);
    let mut all = Vec::with_capacity(bytes);
    while all.len() < bytes {
        let n = MB.min(bytes - all.len());
        let page = &mut buf[skip..skip + n];
        f.read_exact_at(page, all.len() as u64).unwrap();
        all.extend_from_slice(page);
    }
    all
}

pub(crate) fn worst(name: &str, mut ms: Vec<f64>) {
    ms.sort_by(f64::total_cmp);
    let at = |p: f64| ms[((ms.len() - 1) as f64 * p) as usize];
    eprintln!(
        "[disk-moves] {name}: n {} median {:.1} ms p90 {:.1} worst {:.1}",
        ms.len(),
        at(0.5),
        at(0.9),
        at(1.0)
    );
}

pub(crate) fn ms(m: &Moved) -> f64 {
    m.pause.unwrap().as_secs_f64() * 1e3
}

pub(crate) fn rounds(default: usize) -> usize {
    let n = std::env::var("JKDM_ROUNDS").ok();
    n.and_then(|n| n.parse().ok()).unwrap_or(default)
}

/// Whether `m` gave its copy up because loop A, `from`, was still held after the pause's whole wait
/// for it, as udev may do. By design that costs the copy only: the app runs on, on the new device.
fn held_too_long(m: &Moved, from: &Path) -> bool {
    matches!(
        m.error.as_ref().and_then(|e| e.downcast_ref()),
        Some(SubstrateError::LoopHeld { dev, .. }) if Path::new(dev) == from
    )
}

/// Round trips with nothing of ours in their way: every copy is the disk at its pause, block for
/// block, and the app never reads anything but what it wrote last. One copy in 20 may be given up to
/// somebody who looks at loop A, as in the design.
#[test]
#[ignore = "on-box: needs root, loops and dm"]
fn every_copy_is_the_disk_at_its_pause() {
    let s = Scratch::new("trips");
    let mut g = Guest::start(&s);
    let lock = VmLocks::default().try_lock(&s.id).unwrap();
    let (mut out, mut home, mut retried, mut given_up) = (vec![], vec![], 0, 0);
    let rounds = rounds(30);
    for _ in 0..rounds {
        let (from, told) = (g.on(), Told::default());
        let d = s.devices();
        let vm = g.vm(&told, pause::BUDGET, &|_| {});
        let m = there(&lock, &d, &from, &vm);
        let kept = m.error.is_none();
        assert!(
            m.on == On::New && (kept || held_too_long(&m, &from)),
            "{m:?}"
        );
        assert_eq!(g.on(), d.node());
        assert_eq!(told.last().unwrap(), d.loop_dev());
        g.run_for(20);
        if kept {
            out.push(ms(&m));
        } else {
            given_up += 1;
            assert!(given_up <= rounds / 20, "{given_up} given up: {m:?}");
            assert!(d.open_frozen().is_err() && d.still_exact().is_err());
            // Before the way back, which would unbind a loop A that the move forgot.
            s.one_loop_left();
        }
        // Somebody reads loop B meanwhile, and its cache keeps what will be stale by the way back.
        let reader = std::fs::File::open(d.loop_dev()).unwrap();
        reader.read_exact_at(&mut vec![0; guest::BYTES], 0).unwrap();
        if kept {
            g.assert_was(&read_frozen(&d, guest::BYTES));
            d.still_exact().unwrap();
        }
        d.drop_frozen().unwrap();
        home.push(loop {
            let m = back(&lock, &d, &vm);
            if m.on == On::New {
                break ms(&m);
            }
            retried += 1;
            assert!(retried < 20, "{m:?}");
        });
        assert_eq!(g.on(), d.loop_dev());
        drop(reader);
        s.free(d);
        g.run_for(20);
    }
    worst("stand-in, there", out);
    worst("stand-in, back", home);
    eprintln!("[disk-moves] back tried again {retried} times, {given_up} copies given up");
    g.stop_and_check(&s.img);
}

/// The work stalls at each step past a small budget. The app is back at the budget, on a device with
/// all it wrote, and there is never a copy.
#[test]
#[ignore = "on-box: needs root, loops and dm"]
fn a_stall_at_any_step_costs_the_copy_and_not_the_app() {
    let s = Scratch::new("stall");
    let mut g = Guest::start(&s);
    let lock = VmLocks::default().try_lock(&s.id).unwrap();
    let budget = Duration::from_millis(100);
    let mut pauses = vec![];
    for step in [Step::Paused, Step::Ready, Step::Moved, Step::Alone] {
        let stall = |at| {
            if at == step {
                std::thread::sleep(Duration::from_millis(300))
            }
        };
        let (from, told) = (g.on(), Told::default());
        let d = s.devices();
        let m = there(&lock, &d, &from, &g.vm(&told, budget, &stall));
        assert!(m.error.is_some(), "{step:?}: {m:?}");
        let moved = matches!(step, Step::Moved | Step::Alone);
        assert_eq!(m.on, if moved { On::New } else { On::Old }, "{step:?}");
        assert_eq!(
            told.last().unwrap(),
            if moved { d.loop_dev() } else { &from }
        );
        assert!(d.open_frozen().is_err() && d.still_exact().is_err());
        pauses.push(g.last_pause().as_secs_f64() * 1e3);
        g.run_for(20);
        d.drop_frozen().unwrap();
        if moved {
            let m = back(&lock, &d, &g.vm(&told, budget, &stall));
            assert_eq!(m.on == On::New, step != Step::Paused, "{m:?}");
            pauses.push(g.last_pause().as_secs_f64() * 1e3);
        }
        s.free(d);
        g.run_for(20);
    }
    let longest = pauses.iter().copied().fold(0.0, f64::max);
    worst("stalled, as the stand-in saw it (budget 100 ms)", pauses);
    assert!(longest < 250.0, "{longest} ms");
    g.stop_and_check(&s.img);
}

/// Everything that isn't the time: a refusal, a page on the next device, another user of loop A, the
/// wrong lock, records that can't be written.
#[test]
#[ignore = "on-box: needs root, loops and dm"]
fn a_move_that_fails_leaves_the_app_running() {
    let s = Scratch::new("fails");
    let mut g = Guest::start(&s);
    let locks = VmLocks::default();
    let lock = locks.try_lock(&s.id).unwrap();
    let (from, told) = (g.on(), Told::default());

    let d = s.devices();
    let other = locks.try_lock("jkdm-other").unwrap();
    let quiet = |_| {};
    assert!(
        there(&other, &d, &from, &g.vm(&told, pause::BUDGET, &quiet))
            .pause
            .is_none()
    );

    struct Full;
    impl Records for Full {
        fn name(&self, _: &Path) -> Result<()> {
            bail!("no space")
        }
    }
    let m = there(&lock, &d, &from, &g.vm(&Full, pause::BUDGET, &quiet));
    assert!(m.pause.is_none() && m.on == On::Old, "{m:?}");
    s.free(d);

    let d = s.devices();
    let node = d.node().to_path_buf();
    let reader = |at| {
        if at == Step::Paused {
            let f = std::fs::File::open(&node).unwrap();
            f.read_exact_at(&mut [0; 4096], 0).unwrap();
        }
    };
    let m = there(&lock, &d, &from, &g.vm(&told, pause::BUDGET, &reader));
    assert!(
        m.on == On::Old && format!("{m:?}").contains("cached"),
        "{m:?}"
    );
    assert_eq!(told.last().unwrap(), from);
    s.free(d);

    let d = s.devices();
    g.refuse(true);
    let m = there(&lock, &d, &from, &g.vm(&told, pause::BUDGET, &quiet));
    assert!(m.on == On::Old && m.error.is_some(), "{m:?}");
    g.refuse(false);
    s.free(d);
    g.run_for(20);

    // Somebody has loop A open: void after the pause's own wait, and back once it is gone.
    let d = s.devices();
    let holder = std::fs::File::open(&from).unwrap();
    let vm = g.vm(&told, pause::BUDGET, &quiet);
    let m = there(&lock, &d, &from, &vm);
    assert!(m.on == On::New && m.error.is_some(), "{m:?}");
    assert!(m.pause.unwrap() < Duration::from_millis(400), "{m:?}");
    assert!(d.open_frozen().is_err());
    d.drop_frozen().unwrap();
    assert!(back(&lock, &d, &vm).pause.is_none());
    drop(holder);
    let until = Instant::now() + Duration::from_secs(10);
    while back(&lock, &d, &vm).on != On::New {
        assert!(Instant::now() < until);
    }
    s.free(d);
    g.stop_and_check(&s.img);
}
