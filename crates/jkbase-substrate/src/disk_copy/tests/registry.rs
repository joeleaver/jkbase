//! What attaching, growing and destroying a disk do at every phase of a copy.

use super::*;
use crate::pins::Pins;
use crate::{DataDiskProvider, FenceToken, LocalLoop};

/// Far below the 10 s an attach waits for a loop that stays.
const SOON: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// Loop B is bound, or about to be, by a thread that hangs in the kernel.
    Binding,
    Prepared,
    /// Built and frozen, the reader at work.
    Reading,
    /// Read, void or cancelled; the live device still there.
    Dropped,
    /// Going to sleep on loop B, and nobody saw it die.
    OnLoop,
}
const PHASES: [Phase; 5] = [
    Phase::Binding,
    Phase::Prepared,
    Phase::Reading,
    Phase::Dropped,
    Phase::OnLoop,
];

pub(super) fn token() -> FenceToken {
    FenceToken {
        scope: "jkdm".into(),
        epoch: 1,
        source_id: "jkdm".into(),
        holder: "jkdm".into(),
    }
}

/// A sleeping disk in `phase`. What is returned is held by the copier.
fn asleep(lab: &mut Lab, copies: &Copies, phase: Phase) -> Option<File> {
    lab.vm = None;
    let until = Instant::now() + CLOSE_WAIT;
    while !Loops::new().bound_to(&lab.img).unwrap().is_empty() {
        assert!(Instant::now() < until, "loop A stays");
        std::thread::sleep(POLL);
    }
    if phase == Phase::Binding {
        let (dev, held) = lab.bind();
        let c = Cancel::default();
        c.binding(Some(&dev));
        copies.pretend_preparing(&lab.id, c);
        return Some(held);
    }
    let _ = copies.prepare(&lab.id).unwrap();
    if phase == Phase::Prepared {
        return None;
    }
    let d = copies.build(&lab.id).unwrap().upgrade().unwrap();
    d.freeze_asleep().unwrap();
    assert!(copies.keep(&lab.id, token()).is_none());
    match phase {
        Phase::Dropped => d.drop_frozen().unwrap(),
        Phase::OnLoop => copies.on_loop(&lab.id, true),
        _ => {}
    }
    None
}

/// Nothing is left of the copy, once the kernel and udev have let go.
pub(super) fn all_gone(lab: &Lab, what: &str) {
    let until = Instant::now() + CLOSE_WAIT;
    loop {
        let loops = match lab.img.exists() {
            true => Loops::new().bound_to(&lab.img).unwrap(),
            false => vec![],
        };
        let left = lab.place.left().unwrap();
        let ours: Vec<_> = left.iter().filter(|l| **l == lab.id).collect();
        if loops.is_empty() && ours.is_empty() {
            return;
        }
        assert!(Instant::now() < until, "{what}: {loops:?} {ours:?}");
        std::thread::sleep(POLL);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs root, loops and device-mapper"]
async fn a_boot_waits_for_no_copy_and_writes_past_none() {
    for phase in PHASES {
        let mut lab = Lab::new("boot");
        let disks = LocalLoop::open_with(&lab.dir, lab.place.clone()).unwrap();
        let copies = disks.copies_of(&lab.id).unwrap().clone();
        let held = asleep(&mut lab, &copies, phase);
        copies.take_lease(&lab.id);

        let begun = Instant::now();
        let dev = disks.attach_rwo(&lab.id, &token()).await.unwrap().path;
        assert!(begun.elapsed() < SOON, "{phase:?}: {:?}", begun.elapsed());
        lab.vm = Some(rw(&dev));
        lab.write(7, 0, MB);
        lab.vm.as_ref().unwrap().sync_all().unwrap();

        let d = copies.devices(&lab.id);
        assert_eq!(d.is_some(), phase == Phase::Reading, "{phase:?}");
        if let Some(d) = d {
            assert_eq!(dev, d.node());
            assert_eq!(view(&d).unwrap(), vec![1u8; 16 * MB], "the view stays");
            d.still_exact().unwrap();
            // The next boot while the VM before is still dying: never two on one device.
            let (c, id) = (copies.clone(), lab.id.clone());
            let next = std::thread::spawn(move || c.attach(&id));
            std::thread::sleep(Duration::from_millis(300));
            assert!(!next.is_finished(), "two writers");
            lab.vm = None;
            assert_eq!(next.join().unwrap().unwrap().unwrap().0, dev);
        }
        lab.vm = None;
        drop(held);
        copies.end(&lab.id).unwrap();
        disks.detach(&lab.id).await.unwrap();
        copies.forget(&lab.id);
        all_gone(&lab, &format!("{phase:?}"));
        let img = std::fs::read(&lab.img).unwrap();
        assert!(img[..MB].iter().all(|b| *b == 7), "{phase:?}: lost");
        assert!(img[MB..].iter().all(|b| *b == 1), "{phase:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs root, loops and device-mapper"]
async fn growing_and_destroying_a_disk_end_its_copy() {
    for phase in PHASES {
        for destroy in [false, true] {
            let what = format!("{phase:?}, destroy {destroy}");
            let mut lab = Lab::new("end");
            let disks = LocalLoop::open_with(&lab.dir, lab.place.clone()).unwrap();
            let copies = disks.copies_of(&lab.id).unwrap().clone();
            let held = asleep(&mut lab, &copies, phase);
            let reader = (phase == Phase::Reading)
                .then(|| copies.devices(&lab.id).unwrap().open_frozen().unwrap());
            let reads = reader.map(|r| {
                std::thread::spawn(move || {
                    let mut buf = vec![0u8; 2 * MB];
                    let at = buf.as_ptr().align_offset(4096);
                    while r.read_at(&mut buf[at..at + MB], 0).is_ok() {}
                })
            });
            let begun = Instant::now();
            if destroy {
                disks.destroy(&lab.id).await.unwrap();
                assert!(!lab.img.exists());
            } else {
                disks.ensure(&lab.id, 32 * MB as u64).await.unwrap();
                let dev = disks.attach_rwo(&lab.id, &token()).await.unwrap().path;
                assert_eq!(sectors(&File::open(dev).unwrap()).unwrap(), 32 * 2048);
                disks.detach(&lab.id).await.unwrap();
            }
            assert!(begun.elapsed() < SOON, "{what}: {:?}", begun.elapsed());
            if let Some(r) = reads {
                r.join().unwrap();
            }
            assert!(copies.devices(&lab.id).is_none(), "{what}");
            drop(held);
            copies.forget(&lab.id);
            all_gone(&lab, &what);
        }
    }
}

/// Also one that is being prepared when the server begins to go.
#[test]
fn no_copy_begins_once_closed() {
    let copies = Copies::new(
        Place::new("/nonexistent/areas"),
        "/nonexistent".into(),
        Pins::new(Loops::new(), false),
    );
    let c = Cancel::default();
    copies.pretend_preparing("jkdm-a", c.clone());
    copies.close();
    assert!(c.check().is_err());
    let refused = copies.prepare("jkdm-b").err().unwrap().to_string();
    assert!(refused.contains("going down"), "{refused}");
}

/// Of plain files, so that its devices can't be made.
fn prepared(dir: &Path, id: &str) -> Prepared {
    let place = Place {
        prefix: "jkdmnone-",
        ..Place::new(dir.join("areas"))
    };
    let img = dir.join(format!("{id}.img"));
    std::fs::write(&img, [0; 4096]).unwrap();
    let file = || File::open(&img).unwrap();
    let on = || Loop {
        dev: img.clone(),
        held: file(),
    };
    let (area, _) = Area::make(place.area(id), 4096, &Cancel::default()).unwrap();
    Prepared {
        id: id.to_string(),
        ino: identity(&img).unwrap(),
        b: on(),
        c: on(),
        area,
        watch: Watch::new(&file()).unwrap(),
        place,
        img,
    }
}

/// As if they had been made, and the view was frozen.
fn built(p: Prepared) -> CopyDevices {
    CopyDevices {
        live_name: p.place.live(&p.id),
        live: Device {
            dev: 1,
            target: Target::default(),
        },
        node: p.img.clone(),
        frozen_name: p.place.frozen(&p.id),
        frozen: Target::default(),
        id: p.id,
        img: p.img,
        ino: p.ino,
        b: p.b,
        loops: Loops::new(),
        watch: Some(p.watch),
        stray: None,
        removed: AtomicBool::new(false),
        snapshot: Mutex::new(Some((Some(p.c), p.area))),
        view: Mutex::new(View::Exact),
    }
}

/// A boot after that ends the copy. A later copy of the disk is neither ended nor swept by the one
/// before.
#[test]
fn a_copier_that_is_done_voids_its_own_view_alone() {
    let dir = PathBuf::from("/var/tmp").join(format!("jkdm-done-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let copies = Copies::new(
        prepared(&dir, "x").place.clone(),
        dir.clone(),
        Pins::new(Loops::new(), false),
    );
    let d = Arc::new(built(prepared(&dir, "a")));
    // The disk's copy before, whose end comes late.
    let earlier = || copies.pretend_at_work("earlier", Cancel::default());
    let mine = copies.pretend_built(d.clone(), token());
    copies.done("a", earlier());
    assert!(d.is_exact() && copies.is_at_work("a"), "another's");
    copies.done("a", mine);
    assert!(!d.is_exact() && !copies.is_at_work("a"));
    assert!(copies.take_lease("a").is_some(), "the sweep's to release");

    let c = Cancel::default();
    let mine = copies.pretend_at_work("b", c.clone());
    copies.done("b", earlier());
    assert!(c.check().is_ok(), "another's");
    copies.done("b", mine);
    assert!(c.check().is_err());
    drop((copies, d));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The server goes while devices are being made of a preparation: it isn't over until they are there
/// to be seen, or never will be.
#[test]
fn a_copy_that_is_being_built_is_waited_for_once_closed() {
    let dir = PathBuf::from("/var/tmp").join(format!("jkdm-build-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let p = prepared(&dir, "a");
    let copies = Copies::new(p.place.clone(), dir.clone(), Pins::new(Loops::new(), false));
    let c = Cancel::default();
    copies.pretend_preparing("a", c.clone());
    c.park(p).unwrap();
    assert!(copies.over().unwrap());
    let taken = c.take().unwrap();
    copies.close();
    assert!(!copies.over().unwrap(), "it slipped by");
    drop(taken);
    copies.forget("a");
    assert!(copies.over().unwrap());

    // One that fails to be built isn't waited for.
    let c = Cancel::default();
    copies.pretend_preparing("b", c.clone());
    c.park(prepared(&dir, "b")).unwrap();
    assert!(copies.build("b").is_err());
    assert!(copies.over().unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Cancelled before it is taken, it stays the canceller's, and nobody waits for it.
#[test]
fn a_cancelled_preparation_is_not_taken() {
    let dir = PathBuf::from("/var/tmp").join(format!("jkdm-taken-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let c = Cancel::default();
    c.park(prepared(&dir, "a")).unwrap();
    // The canceller's first half.
    c.0.cancelled.store(true, Ordering::SeqCst);
    assert!(c.take().is_err() && !c.is_taken());
    assert!(c.stop().is_some());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_a_frozen_device_that_fails_holds_nothing() {
    let p = Place::new("/x");
    let on = |kind: &str| {
        let target = Target {
            kind: kind.into(),
            ..Target::default()
        };
        Ok(Some(Device { dev: 1, target }))
    };
    let (live, frozen) = (p.live("a"), p.frozen("a"));
    assert!(!p.holds(&frozen, &on("error")));
    assert!(!p.holds(&frozen, &Ok(None)) && !p.holds(&live, &Ok(None)));
    assert!(p.holds(&frozen, &on("snapshot")));
    assert!(p.holds(&frozen, &err("a table waits")));
    assert!(p.holds(&live, &on("snapshot-origin")) && p.holds(&live, &on("error")));
}

/// Two places share the kernel's list. A device of the other's would keep this one's copies from ever
/// being over, and one that names no disk keeps those of whoever answers for it.
#[test]
fn only_a_places_own_devices_hold_it_up() {
    let of = |owns| Place {
        owns,
        ..Place::new("/x")
    };
    let app = of(|id| id != Some("m"));
    let mail = of(|id| id == Some("m"));
    let names = || vec![app.live("a"), app.live("m"), format!("{PREFIX}what")];
    let there = |_: &str| err("can't be told");
    assert_eq!(
        app.holding_of(names(), there),
        [app.live("a"), format!("{PREFIX}what")]
    );
    assert_eq!(mail.holding_of(names(), there), [app.live("m")]);
    assert!(app.holding_of(names(), |_| Ok(None)).is_empty());
}

/// Its area would be made where nobody who clears up looks for it.
#[test]
fn no_copy_is_begun_of_another_places_disk() {
    let dir = PathBuf::from("/var/tmp").join(format!("jkd-other-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("m.img"), [0; 4096]).unwrap();
    let place = Place {
        owns: |id| id != Some("m"),
        ..Place::new(dir.join("areas"))
    };
    let copies = Copies::new(place, dir.clone(), Pins::new(Loops::new(), false));
    let Err(e) = copies.prepare("m") else {
        panic!("it was begun");
    };
    assert!(e.to_string().contains("not a disk of these"), "{e}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A VM that gets up on loop B: its copy's reader gets nothing more, nor does its copier have a say, and
/// what is left goes with the sweep, though that reader still has the frozen device open.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_view_is_gone_before_its_vm_runs_on() {
    let mut lab = Lab::new("up");
    lab.vm = None;
    let until = Instant::now() + CLOSE_WAIT;
    while !Loops::new().bound_to(&lab.img).unwrap().is_empty() {
        assert!(Instant::now() < until, "loop A stays");
        std::thread::sleep(POLL);
    }
    let disks = LocalLoop::open_with(&lab.dir, lab.place.clone()).unwrap();
    let copies = disks.copies_of(&lab.id).unwrap().clone();
    let _copier = copies.prepare(&lab.id).unwrap();
    let d = copies.build(&lab.id).unwrap().upgrade().unwrap();
    d.freeze_asleep().unwrap();
    let reader = d.open_frozen().unwrap();
    copies.on_loop(&lab.id, true);
    assert!(copies.left().unwrap().is_empty(), "its copier is at work");

    copies
        .void_for_run(&lab.id)
        .unwrap()
        .end_view(CLOSE_WAIT)
        .unwrap();
    assert!(d.open_frozen().is_err() && d.still_exact().is_err());
    let area = lab.place.area(&lab.id);
    assert!(!area.exists(), "the area is still there");
    assert_eq!(copies.left().unwrap(), [lab.id.clone()]);
    drop((reader, d));
    copies.end(&lab.id).unwrap();
    all_gone(&lab, "after the VM got up");
}

/// A server that comes back to a VM on the live device holds both devices, and lets go of both once the
/// VM is dead and its disk deleted. The writer is another process, as this one's pins are open here.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs root, loops and device-mapper"]
async fn a_writer_on_the_live_device_is_adopted_with_both_held() {
    let mut lab = Lab::new("adopt");
    let disks = LocalLoop::open_with(&lab.dir, lab.place.clone()).unwrap();
    let disks = disks.keeping_pins();
    let copies = disks.copies_of(&lab.id).unwrap().clone();
    let _copier = copies.prepare(&lab.id).unwrap();
    let d = copies.build(&lab.id).unwrap().upgrade().unwrap();
    lab.there(&d).unwrap();
    let (b, live) = (d.loop_dev().to_path_buf(), d.node().to_path_buf());
    drop(d);
    let mut sleep = std::process::Command::new("sleep");
    let vm = sleep.arg("600").stdin(lab.vm.take().unwrap()).spawn();
    // It has the device from the command, which would keep it open here.
    drop(sleep);
    let mut vm = vm.unwrap();
    let since = crate::writer::process_starttime(vm.id()).unwrap();
    let on = b.to_str().unwrap();
    let token = token();
    let adopted = disks.adopt_writer(&lab.id, &token, on, vm.id(), since);
    let adopted = adopted.await;
    let held = copies.held(&lab.id);
    vm.kill().unwrap();
    vm.wait().unwrap();
    adopted.unwrap();
    assert_eq!(held, [b, live]);
    disks.destroy(&lab.id).await.unwrap();
    assert!(copies.held(&lab.id).is_empty() && !lab.img.exists());
    all_gone(&lab, "adopted");
}
