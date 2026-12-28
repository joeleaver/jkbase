//! What a server that was killed, or a copier that gave up, leaves on a disk; that a boot of the app
//! and the sweep remove it; and that nothing else is touched.

use super::registry::{all_gone, token};
use super::*;
use crate::pins::Pins;
use crate::{DataDiskProvider, LocalLoop};
use std::io::ErrorKind;

const SECTORS: u64 = 16 * MB as u64 / 512;

/// Dead is dead, reaped or not and whoever has its pid now; one that merely can't be looked at isn't.
#[test]
fn a_dead_vm_has_nothing_open_and_a_hidden_one_is_an_error() {
    use std::process::{Command, Stdio};
    let null = Path::new("/dev/null");
    let mut sleep = Command::new("sleep");
    let mut vm = sleep.arg("600").stdin(Stdio::null()).spawn().unwrap();
    let pid = vm.id();
    let started = crate::writer::process_starttime(pid).unwrap();
    assert!(has_open_still(pid, started, null).unwrap());
    assert!(!has_open_still(pid, started, Path::new("/dev/zero")).unwrap());
    assert!(!has_open_still(pid, started - 1, null).unwrap(), "reused");
    assert!(has_open_still(pid, started, Path::new("/dev/no-such")).is_err());

    vm.kill().unwrap();
    let stat = format!("/proc/{pid}/stat");
    while !std::fs::read_to_string(&stat).unwrap().contains(") Z ") {
        std::thread::sleep(POLL);
    }
    assert!(!has_open_still(pid, started, null).unwrap(), "a zombie");
    vm.wait().unwrap();
    assert!(has_open(pid, null).is_err());
    assert!(!has_open_still(pid, started, null).unwrap(), "reaped");

    // Root can look at everybody.
    if std::fs::read_dir("/proc/1/fd").is_err() {
        let started = crate::writer::process_starttime(1).unwrap();
        assert!(has_open_still(1, started, null).is_err());
    }
}

/// An attach by a server that knows of no copy, then the VM's end.
fn boot(lab: &Lab) -> Result<PathBuf> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let disks = LocalLoop::open_with(&lab.dir, lab.place.clone()).unwrap();
        let dev = disks.attach_rwo(&lab.id, &token()).await?.path;
        disks.detach(&lab.id).await?;
        Ok(dev)
    })
}

/// As a kill leaves it: no destructor runs. The descriptors go, as with the process.
fn killed(d: CopyDevices) {
    let d = std::mem::ManuallyDrop::new(d);
    let close = |l: &Loop| {
        // SAFETY: the value is never used again, nor dropped.
        unsafe { libc::close(l.held.as_raw_fd()) };
    };
    close(&d.b);
    if let Some((Some(c), _)) = &*d.snapshot() {
        close(c);
    }
}

fn origin(d: &CopyDevices) -> Target {
    d.live.target.clone()
}

/// Wait until the kernel has unbound `dev` from the image.
fn gone(lab: &Lab, dev: &Path) {
    let until = Instant::now() + CLOSE_WAIT;
    let on = |l: &String| Path::new(l) == dev;
    while Loops::new().bound_to(&lab.img).unwrap().iter().any(on) {
        assert!(Instant::now() < until, "{dev:?} stays");
        std::thread::sleep(POLL);
    }
}

/// The states between any two calls of ours. With a live device the VM is on it.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn every_half_made_or_half_removed_copy_is_cleared_by_a_boot() {
    type Make = fn(&Lab, CopyDevices);
    let states: [(&str, bool, Make); 10] = [
        ("whole", true, |_, d| killed(d)),
        ("frozen-blank", false, |_, d| {
            dm::remove(&d.live_name).unwrap();
            dm::remove(&d.frozen_name).unwrap();
            dm::create_blank(&d.frozen_name).unwrap();
            killed(d);
        }),
        ("frozen-waits", false, |l, d| {
            let (f, t) = (l.place.frozen(&l.id), d.frozen.clone());
            dm::remove(&d.live_name).unwrap();
            dm::remove(&f).unwrap();
            dm::create_blank(&f).unwrap();
            dm::load(&f, &t, true).unwrap();
            killed(d);
        }),
        ("frozen-only", false, |_, d| {
            dm::remove(&d.live_name).unwrap();
            killed(d);
        }),
        ("live-blank", false, |_, d| {
            dm::remove(&d.live_name).unwrap();
            dm::create_blank(&d.live_name).unwrap();
            killed(d);
        }),
        ("live-waits", false, |_, d| {
            let t = origin(&d);
            dm::remove(&d.live_name).unwrap();
            dm::create_blank(&d.live_name).unwrap();
            dm::load(&d.live_name, &t, false).unwrap();
            killed(d);
        }),
        ("fail-waits", true, |_, d| {
            dm::load(&d.frozen_name, &dm::failing(SECTORS), true).unwrap();
            killed(d);
        }),
        ("failed", true, |_, d| {
            dm::fail(&d.frozen_name, SECTORS).unwrap();
            killed(d);
        }),
        ("frozen-gone", true, |_, d| {
            dm::fail(&d.frozen_name, SECTORS).unwrap();
            dm::remove(&d.frozen_name).unwrap();
            killed(d);
        }),
        ("area-only", false, |l, d| {
            d.remove().unwrap();
            std::fs::create_dir_all(l.place.areas.join(&l.id)).unwrap();
            std::fs::write(l.place.area(&l.id), b"x").unwrap();
        }),
    ];
    for (state, on_live, make) in states {
        let mut lab = Lab::new(&format!("half-{state}"));
        let d = lab.devices();
        if on_live {
            lab.there(&d).unwrap();
            lab.write(7, 0, MB);
        }
        make(&lab, d);
        assert!(lab.place.has(&lab.id).unwrap(), "{state}");
        if on_live {
            // The next server finds the VM's device, and the VM comes back.
            let Leftover::Devices(d) = lab
                .place
                .leftover(&lab.id, &lab.img)
                .unwrap_or_else(|e| panic!("{state}: {e}"))
            else {
                panic!("{state}: the VM's device wasn't found");
            };
            assert!(d.open_frozen().is_err(), "{state}: never a copy");
            d.drop_frozen().unwrap();
            let doubt = lab.doubt();
            d.back(&doubt).unwrap().ready().unwrap();
            killed(*d);
        }
        lab.vm = None;
        let dev = boot(&lab).unwrap_or_else(|e| panic!("{state}: {e}"));
        assert!(dev.to_string_lossy().starts_with("/dev/loop"), "{state}");
        all_gone(&lab, state);
        let img = std::fs::read(&lab.img).unwrap();
        assert_eq!(img[0], if on_live { 7 } else { 1 }, "{state}: lost");
    }
}

/// The part of [`a_server_killed_while_it_drops_the_view`] that is killed.
#[test]
#[ignore = "run by the other test here"]
fn a_server_that_drops_the_view() {
    let Ok(id) = std::env::var("JKDM_ID") else {
        return;
    };
    let dir = PathBuf::from("/var/tmp").join(&id);
    let mut lab = std::mem::ManuallyDrop::new(Lab {
        img: dir.join(format!("{id}.img")),
        place: Place {
            prefix: prefix(),
            ..Place::new(dir.join("areas"))
        },
        a: PathBuf::new(),
        vm: None,
        dir,
        id,
    });
    let (a, held) = lab.bind();
    lab.vm = Some(rw(&a));
    lab.a = a;
    drop(held);
    let d: &'static CopyDevices = Box::leak(Box::new(lab.devices()));
    lab.there(d).unwrap();
    for i in 0..8 {
        let f = d.open_frozen().unwrap();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 3 * MB];
            let s = buf.as_ptr().align_offset(4096);
            while f
                .read_exact_at(&mut buf[s..s + 2 * MB], i * 2 * MB as u64)
                .is_ok()
            {}
        });
    }
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(lab.dir.join("go"), "").unwrap();
    d.drop_frozen().unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Real SIGKILLs, 0 to 1.1 ms into the dropping of a view with eight readers. JKDM_KILLS: how many.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_server_killed_while_it_drops_the_view() {
    let kills = std::env::var("JKDM_KILLS").map_or(60, |n| n.parse().unwrap());
    let (mut waited, mut stuck) = (0, Vec::new());
    for i in 0..kills {
        let mut lab = Lab::new(&format!("kill{i}"));
        lab.vm = None;
        gone(&lab, &lab.a);
        let mut server = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "disk_copy::tests::leftovers::a_server_that_drops_the_view",
            ])
            .env("JKDM_ID", &lab.id)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while !lab.dir.join("go").exists() {
            assert!(Instant::now() < until, "it never got there");
            std::hint::spin_loop();
        }
        let begun = Instant::now();
        while begun.elapsed() < Duration::from_micros(i % 20 * 60) {
            std::hint::spin_loop();
        }
        server.kill().unwrap();
        server.wait().unwrap();
        waited += u32::from(dm::waiting(&lab.place.frozen(&lab.id)).unwrap().is_some());
        match boot(&lab) {
            Ok(_) => all_gone(&lab, "killed"),
            Err(e) => stuck.push(format!("{i}: {e}")),
        }
    }
    eprintln!(
        "{kills} kills, {waited} with a table left waiting, {} stuck",
        stuck.len()
    );
    assert!(stuck.is_empty(), "{stuck:#?}");
}

/// A copier that panics or returns early. What nobody uses goes at once; a VM keeps its device, and
/// the rest can still be told for what it is.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn devices_that_are_dropped_go_or_are_found_again() {
    let lab = Lab::new("drop-idle");
    drop(lab.devices());
    assert!(!lab.place.has(&lab.id).unwrap(), "nobody used them");

    // A VM on the live device, and a reader that doesn't close.
    let mut lab = Lab::new("drop-used");
    let d = lab.devices();
    lab.there(&d).unwrap();
    let reader = d.open_frozen().unwrap();
    drop(d);
    for _ in 0..2 {
        let found = lab.place.leftover(&lab.id, &lab.img);
        assert!(matches!(found, Ok(Leftover::Devices(_))));
    }
    lab.write(8, 0, MB);
    drop(reader);
    lab.vm = None;
    boot(&lab).unwrap();
    all_gone(&lab, "dropped");
    assert_eq!(std::fs::read(&lab.img).unwrap()[0], 8);
}

/// A VM that dies more slowly than anybody waits: one try fails, and the next boot isn't the worse.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_boot_clears_what_a_slow_death_kept() {
    let mut lab = Lab::new("slow");
    let d = lab.devices();
    lab.there(&d).unwrap();
    killed(d);
    let swept = lab
        .place
        .clear(&lab.id, &lab.img, Duration::from_millis(50));
    assert!(matches!(swept, Err(SubstrateError::DiskInUse { .. })));
    // It is still dying when the boot begins.
    let vm = lab.vm.take();
    let dying = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        drop(vm);
    });
    boot(&lab).unwrap();
    dying.join().unwrap();
    all_gone(&lab, "slow");
}

/// A copier that holds the frozen device and doesn't read, so that it sees no `EIO`: it holds no disk.
/// The copy's area goes at once, and the device when the sweep finds it closed.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn an_idle_reader_holds_up_no_boot() {
    let mut lab = Lab::new("idle");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let disks = LocalLoop::open_with(&lab.dir, lab.place.clone()).unwrap();
    let copies = disks.copies_of(&lab.id).unwrap().clone();
    let copier = copies.prepare(&lab.id).unwrap();
    let d = copies.build(&lab.id).unwrap().upgrade().unwrap();
    lab.there(&d).unwrap();
    let reader = d.open_frozen().unwrap();
    d.void("its lease is lost");
    drop(d);
    lab.vm = None;
    for n in 1..=3 {
        let begun = Instant::now();
        rt.block_on(async {
            let dev = disks.attach_rwo(&lab.id, &token()).await;
            let dev = dev.unwrap_or_else(|e| panic!("boot {n}: {e}")).path;
            assert!(dev.to_string_lossy().starts_with("/dev/loop"), "{dev:?}");
            disks.detach(&lab.id).await.unwrap();
        });
        let took = begun.elapsed();
        assert!(took < Duration::from_secs(3), "boot {n} took {took:?}");
        assert!(!lab.place.area(&lab.id).exists());
        assert!(copies.left().unwrap().contains(&lab.id), "not forgotten");
        assert!(copies.take_over(&lab.id).is_err(), "the sweep hears of it");
    }
    drop((reader, copier));
    lab.place.clear(&lab.id, &lab.img, CLOSE_WAIT).unwrap();
    all_gone(&lab, "idle");
}

/// Nor does it keep a VM from the way back, and nor the sweep its lock.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn an_idle_reader_holds_up_no_way_back() {
    let mut lab = Lab::new("idle-back");
    let d = lab.devices();
    lab.there(&d).unwrap();
    let reader = d.open_frozen().unwrap();
    let begun = Instant::now();
    assert!(d.drop_frozen().is_err(), "it is told of");
    assert!(begun.elapsed() < Duration::from_secs(2));
    let doubt = lab.doubt();
    d.back(&doubt).unwrap().ready().unwrap();
    drop(reader);
}

/// Deleted with its image, or with the area and its directory: known by the kernel's name for them.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn devices_over_deleted_files_are_still_this_disks() {
    for what in ["area", "image", "replaced"] {
        let mut lab = Lab::new(&format!("deleted-{what}"));
        let d = lab.devices();
        lab.there(&d).unwrap();
        killed(d);
        lab.vm = None;
        match what {
            "area" => std::fs::remove_dir_all(lab.place.areas.join(&lab.id)).unwrap(),
            "image" => std::fs::remove_file(&lab.img).unwrap(),
            _ => {
                let new = lab.dir.join("new");
                std::fs::write(&new, vec![2u8; 16 * MB]).unwrap();
                std::fs::rename(new, &lab.img).unwrap();
            }
        }
        let cleared = lab.place.clear(&lab.id, &lab.img, CLOSE_WAIT);
        cleared.unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(!lab.place.has(&lab.id).unwrap(), "{what}");
    }
}

/// Our names over anything else are refused, and stay as they are.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_table_that_is_not_ours_is_left_alone() {
    let lab = Lab::new("foreign");
    let other = Lab::new("foreign-other");
    let number = |l: &Lab| {
        let m = std::fs::metadata(&l.a).unwrap().rdev();
        format!("{}:{}", libc::major(m), libc::minor(m))
    };
    let (ours, theirs) = (number(&lab), number(&other));
    let (live, frozen) = (lab.place.live(&lab.id), lab.place.frozen(&lab.id));
    let t = |kind: &str, params: String| Target {
        sectors: SECTORS,
        kind: kind.into(),
        params,
    };
    let cases = [
        (&live, t("snapshot-origin", theirs.clone())),
        (&live, t("linear", format!("{ours} 0"))),
        (&live, dm::failing(SECTORS)),
        (&frozen, t("snapshot", format!("{theirs} {ours} N 128"))),
        // Over the right disk, but the other loop is no area.
        (&frozen, t("snapshot", format!("{ours} {theirs} N 128"))),
        (&frozen, t("linear", format!("{ours} 0"))),
    ];
    for (name, table) in cases {
        for waits in [false, true] {
            if waits {
                dm::create_blank(name).unwrap();
                dm::load(name, &table, false).unwrap();
            } else {
                dm::create(name, &table, false).unwrap();
            }
            let refused = lab.place.clear(&lab.id, &lab.img, Duration::ZERO);
            assert!(refused.is_err(), "{name} {table:?} {waits}");
            let there = match waits {
                true => dm::waiting(name).unwrap(),
                false => dm::lookup(name).unwrap().map(|d| d.target),
            };
            assert_eq!(there, Some(table.clone()), "touched");
            dm::remove(name).unwrap();
        }
    }
}

/// A frozen device that can't be told costs the VM on a good live one nothing.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_foreign_frozen_device_does_not_keep_the_vm() {
    let mut lab = Lab::new("stray");
    let other = Lab::new("stray-other");
    let d = lab.devices();
    lab.there(&d).unwrap();
    d.drop_frozen().unwrap();
    killed(d);
    let m = std::fs::metadata(&other.a).unwrap().rdev();
    let table = Target {
        sectors: SECTORS,
        kind: "linear".into(),
        params: format!("{}:{} 0", libc::major(m), libc::minor(m)),
    };
    let frozen = lab.place.frozen(&lab.id);
    dm::create(&frozen, &table, true).unwrap();
    let found = lab.place.leftover(&lab.id, &lab.img).unwrap();
    let Leftover::Devices(d) = found else {
        panic!("the VM's device wasn't found");
    };
    assert!(d.drop_frozen().is_err(), "it is told of");
    let doubt = lab.doubt();
    let step = d.back(&doubt).unwrap();
    step.ready().unwrap();
    lab.vm = Some(rw(d.loop_dev()));
    drop(step);
    assert!(d.remove().is_err());
    assert!(dm::lookup(&d.live_name).unwrap().is_none());
    assert!(dm::lookup(&frozen).unwrap().is_some());
    dm::remove(&frozen).unwrap();
}

/// A copier that is gone without a word: its copy is the sweep's, and until then nobody's to renew.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn only_an_abandoned_copy_is_taken_over() {
    let mut lab = Lab::new("abandoned");
    let lab_id = lab.id.clone();
    let copies = Copies::new(
        lab.place.clone(),
        lab.dir.clone(),
        Pins::new(Loops::new(), false),
    );
    // Others' are listed too.
    let mine = || {
        let mut ids = copies.left().unwrap();
        ids.retain(|id| *id == lab_id);
        ids
    };
    for built in [true, false] {
        let copier = copies.prepare(&lab.id).unwrap();
        if built {
            let d = copies.build(&lab.id).unwrap().upgrade().unwrap();
            lab.there(&d).unwrap();
        }
        assert_eq!(mine(), Vec::<String>::new());
        assert!(copies.take_over(&lab.id).unwrap().is_none());
        drop(copier);
        assert_eq!(mine(), [lab.id.clone()]);
        assert!(copies.prepare(&lab.id).is_err(), "not beside what is left");
        lab.vm = None;
        let taken = copies.take_over(&lab.id).unwrap().unwrap();
        assert!(copies.prepare(&lab.id).is_err(), "not while it is cleared");
        assert_eq!(taken.devices.is_some(), built);
        if let Some(d) = &taken.devices {
            // Not now: whoever hibernates the VM still finds the device it is on.
            let vm = rw(d.node());
            assert!(d.remove_within(Duration::ZERO).is_err());
            drop(taken);
            assert!(copies.devices(&lab.id).is_some());
            assert_eq!(mine(), [lab.id.clone()]);
            drop(vm);
            assert_eq!(copies.end(&lab.id).unwrap(), None);
        } else {
            drop(taken);
        }
        assert_eq!(mine(), Vec::<String>::new());
    }
}

/// The kernel takes a loop off its list before it closes the file. A loop whose file somebody else
/// keeps open shows that moment at any length.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_loop_that_has_gone_but_not_closed_is_waited_for() {
    let mut lab = Lab::new("late");
    // Loop A anew, over a file that stays open.
    lab.vm = None;
    gone(&lab, &lab.a);
    let file = rw(&lab.img);
    let (a, held) = loop_dev::bind(&file, &lab.img, &|_| {}).unwrap();
    lab.vm = Some(rw(&a));
    lab.a = a;
    drop(held);
    let d = lab.devices();
    // A close before the pause isn't loop A's.
    drop(rw(&lab.img));
    let e = lab.there(&d).unwrap_err().to_string();
    assert!(e.contains("wasn't seen"), "{e}");
    drop(d);
    drop(file);

    let mut lab = Lab::new("late-end");
    let d = lab.devices();
    lab.there(&d).unwrap();
    let file = rw(&lab.img);
    let (dev, held) = loop_dev::bind(&file, &lab.img, &|_| {}).unwrap();
    drop(held);
    gone(&lab, &dev);
    let closes = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(file);
    });
    let e = d.still_exact().unwrap_err().to_string();
    assert!(e.contains("open for writing"), "{e}");
    closes.join().unwrap();
}

/// A server that goes down stops a long push, and that isn't a lost write. A failed one is, for this
/// run of the VM alone.
#[test]
fn a_mark_is_one_runs_and_stays_only_after_a_failure() {
    static STOP: AtomicBool = AtomicBool::new(false);
    let dir = std::env::temp_dir().join(format!("{}mark-{}", prefix(), std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let doubt = Doubt::new(dir.join("mark"), "1-1");
    let mark = dir.join("mark-1-1");
    let seen = |r: std::io::Result<bool>| {
        let r = doubt.marked(|| {
            assert!(mark.exists(), "there before the push");
            // Another push would end by taking this one's mark along.
            let other = doubt.marked(|| unreachable!("two at once"));
            assert!(matches!(other, Err(SubstrateError::PushGoesOn)));
            assert!(doubt.check().is_err() && !doubt.is_lasting());
            r
        });
        (r, mark.exists())
    };
    assert!(matches!(seen(Ok(true)), (Ok(()), false)));
    let (stopped, left) = seen(Ok(false));
    assert!(!matches!(stopped, Err(SubstrateError::WriteLost(_)) | Ok(())) && !left);
    let (failed, left) = seen(Err(ErrorKind::Other.into()));
    assert!(matches!(failed, Err(SubstrateError::WriteLost(_))) && left);
    assert!(matches!(doubt.check(), Err(SubstrateError::WriteLost(_))));
    assert!(doubt.is_lasting());
    Doubt::new(dir.join("mark"), "1-2").check().unwrap();

    let file = File::create(dir.join("dev")).unwrap();
    file.set_len(MB as u64).unwrap();
    let stop = || STOP.load(Ordering::SeqCst);
    assert!(crate::page_cache::push_until(&file, MB as u64, stop).unwrap());
    STOP.store(true, Ordering::SeqCst);
    assert!(!crate::page_cache::push_until(&file, MB as u64, stop).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}
