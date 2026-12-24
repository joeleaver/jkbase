//! What attaching, growing and destroying a disk do at every phase of a copy.

use super::*;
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
        let copies = disks.copies().unwrap().clone();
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
            let copies = disks.copies().unwrap().clone();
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
    let copies = Copies::new(Place::new("/nonexistent/areas"), "/nonexistent".into());
    let c = Cancel::default();
    copies.pretend_preparing("jkdm-a", c.clone());
    copies.close();
    assert!(c.check().is_err());
    let refused = copies.prepare("jkdm-b").err().unwrap().to_string();
    assert!(refused.contains("going down"), "{refused}");
}
