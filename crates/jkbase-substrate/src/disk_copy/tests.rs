//! The ones that need root make real loops and dm devices over small files in /var/tmp, all named
//! `jkdm-…` or as JKDM_PREFIX says, and remove them also when they fail:
//!
//!   cargo test -p jkbase-substrate --no-run
//!   sudo timeout -k 5 120 <test-bin> --ignored disk_copy

use super::*;
use crate::page_cache::pages;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

mod interrupted;
mod leftovers;
mod registry;

const MB: usize = 1 << 20;

/// What every name here starts with, so that two runs at once don't meet.
fn prefix() -> &'static str {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var("JKDM_PREFIX").unwrap_or_else(|_| "jkdm-".into()))
}

/// An image of 16 MiB of ones, and a "VM" that has it open through loop A.
struct Lab {
    dir: PathBuf,
    img: PathBuf,
    id: String,
    place: Place,
    a: PathBuf,
    vm: Option<File>,
}

impl Lab {
    fn new(tag: &str) -> Self {
        let id = format!("{}{tag}-{}", prefix(), std::process::id());
        let dir = PathBuf::from("/var/tmp").join(&id);
        std::fs::create_dir(&dir).unwrap();
        let img = dir.join(format!("{id}.img"));
        std::fs::write(&img, vec![1u8; 16 * MB]).unwrap();
        let place = Place {
            prefix: prefix(),
            ..Place::new(dir.join("areas"))
        };
        let mut lab = Self {
            dir,
            img,
            id,
            place,
            a: PathBuf::new(),
            vm: None,
        };
        let (a, held) = lab.bind();
        lab.vm = Some(rw(&a));
        lab.a = a;
        drop(held);
        lab
    }

    fn bind(&self) -> (PathBuf, File) {
        loop_dev::bind(&rw(&self.img), &self.img, &|_| {}).unwrap()
    }

    fn devices(&self) -> CopyDevices {
        Prepared::new(&self.place, &self.id, &self.img, &Cancel::default())
            .unwrap()
            .build()
            .unwrap()
    }

    fn doubt(&self) -> Doubt {
        Doubt::new(self.place.areas.with_extension("doubt"), "this vm")
    }

    /// The move there as the server makes it, the VM paused throughout.
    fn there(&mut self, d: &CopyDevices) -> Result<()> {
        let doubt = self.doubt();
        let mut step = d.there(&self.a, &doubt)?;
        step.ready()?;
        self.vm = Some(rw(d.node()));
        step.left()?;
        d.committed();
        Ok(())
    }

    fn write(&self, byte: u8, at: usize, len: usize) {
        let vm = self.vm.as_ref().unwrap();
        vm.write_all_at(&vec![byte; len], at as u64).unwrap();
        vm.sync_all().unwrap();
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.vm = None;
        for name in [self.place.frozen(&self.id), self.place.live(&self.id)] {
            let _ = dm::clear_waiting(&name);
            let _ = remove(&name, &self.id, Instant::now() + CLOSE_WAIT);
        }
        let _ = std::process::Command::new("sh")
            .arg("-c")
            .arg("for l in $(losetup -n -O NAME -j \"$0\"); do losetup -d $l; done")
            .arg(&self.img)
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn rw(p: &Path) -> File {
    File::options().read(true).write(true).open(p).unwrap()
}

/// What the frozen device shows, whole.
fn view(d: &CopyDevices) -> std::io::Result<Vec<u8>> {
    let f = d.open_frozen().unwrap();
    let mut buf = vec![0u8; 17 * MB];
    let skip = buf.as_ptr().align_offset(4096);
    let out = &mut buf[skip..skip + 16 * MB];
    f.read_exact_at(out, 0)?;
    Ok(out.to_vec())
}

/// A copy under way, then `meddle`; what the check at its end says.
fn after(tag: &str, meddle: impl FnOnce(&Lab, &CopyDevices)) -> Result<()> {
    let mut lab = Lab::new(tag);
    let d = lab.devices();
    lab.there(&d).unwrap();
    d.still_exact().unwrap();
    meddle(&lab, &d);
    let said = d.still_exact();
    if said.is_err() {
        assert!(d.still_exact().is_err(), "void stays void");
        assert!(d.open_frozen().is_err());
    }
    said
}

#[test]
fn names_and_areas_can_not_collide() {
    let p = Place::new("/x");
    assert_eq!(p.live("a"), "jkbdisk-live:a");
    assert_eq!(p.frozen("a.db"), "jkbdisk-frozen:a.db");
    for bad in ["a:b", "a/b", "..", ""] {
        assert!(validate_id(bad).is_err());
    }
}

#[test]
fn an_area_holds_a_small_disk_whole_and_is_capped() {
    let place = Place::new("/areas");
    assert!(place.area_bytes(1 << 30) > 1 << 30);
    assert_eq!(place.area_bytes(8 << 30), AREA_MAX);
}

#[test]
fn an_area_is_whole_chunks() {
    let mut place = Place::new("/areas");
    let chunk = CHUNK * 512;
    // With its 2%, one chunk and a bit.
    assert_eq!(place.area_bytes(chunk), 2 * chunk);
    place.area_max = chunk + 1;
    assert_eq!(place.area_bytes(1 << 30), 2 * chunk);
}

#[test]
fn a_cancelled_preparation_leaves_nothing() {
    let dir = std::env::temp_dir().join(format!("{}cancel-{}", prefix(), std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let c = Cancel::default();
    c.cancel();
    assert!(Area::make(dir.join("id/area"), 1 << 20, &c).is_err());
    assert!(!dir.join("id").exists());
    std::fs::remove_dir(&dir).unwrap();
}

#[test]
#[ignore = "needs root: loops and dm"]
fn the_view_stays_and_the_live_disk_goes_on() {
    let mut lab = Lab::new("view");
    lab.write(2, 0, MB);
    let d = lab.devices();
    let (b, node) = (d.loop_dev().to_path_buf(), d.node().to_path_buf());
    assert!(d.open_frozen().is_err(), "nothing to read before the move");
    lab.there(&d).unwrap();
    assert!(d.there(&b, &lab.doubt()).is_err(), "one move per copy");
    assert!(!d.was_written().unwrap(), "by the move itself");
    let vm = lab.vm.as_ref().unwrap();
    vm.write_all_at(&[3; 4096], (MB / 2) as u64).unwrap();
    assert!(d.was_written().unwrap(), "in the cache");
    lab.write(3, MB / 2, MB);
    assert!(d.was_written().unwrap(), "written down");
    let v = view(&d).unwrap();
    assert!(v[..MB].iter().all(|b| *b == 2) && v[MB..].iter().all(|b| *b == 1));
    d.still_exact().unwrap();

    assert!(d.back(&lab.doubt()).is_err(), "not while the view is there");
    let reader = d.open_frozen().unwrap();
    // Tried twice, so that no reader has to be quick: the first swaps the table, the second removes.
    let e = d.drop_frozen().unwrap_err();
    assert!(matches!(e, SubstrateError::DiskInUse { .. }), "{e}");
    assert!(!lab.place.area(&lab.id).exists());
    let mut page = vec![0u8; 8192];
    let skip = page.as_ptr().align_offset(4096);
    let e = reader.read_at(&mut page[skip..skip + 4096], 0).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EIO));
    drop(reader);
    d.drop_frozen().unwrap();

    let doubt = lab.doubt();
    let step = d.back(&doubt).unwrap();
    step.ready().unwrap();
    lab.vm = Some(rw(&b));
    drop(step);
    d.remove().unwrap();
    d.remove().unwrap();
    drop(d);
    assert!(
        lab.place
            .devices()
            .unwrap()
            .iter()
            .all(|n| !n.ends_with(&lab.id))
    );
    let mut head = vec![0u8; 2 * MB];
    lab.vm
        .as_ref()
        .unwrap()
        .read_exact_at(&mut head, 0)
        .unwrap();
    assert!(head[MB / 2..MB * 3 / 2].iter().all(|b| *b == 3), "stale");
    // Loop B goes with the VM.
    assert_eq!(Loops::new().bound_to(&lab.img).unwrap().len(), 1);
    lab.vm = None;
    let until = Instant::now() + Duration::from_secs(5);
    while !Loops::new().bound_to(&lab.img).unwrap().is_empty() {
        assert!(Instant::now() < until, "loop B is left: {node:?}");
        std::thread::sleep(POLL);
    }
}

/// Reading the image is nobody's harm; each of the others voids the copy.
#[test]
#[ignore = "needs root: loops and dm"]
fn whoever_else_could_write_voids_the_copy() {
    after("read", |l, _| drop(std::fs::read(&l.img).unwrap())).unwrap();
    let e = after("stays", |l, _| {
        let (dev, held) = l.bind();
        std::mem::forget((rw(&dev), held));
    });
    assert!(e.unwrap_err().to_string().contains("also on the image"));
    let e = after("came-and-went", |l, _| {
        let (dev, held) = l.bind();
        rw(&dev).write_all_at(&[9; 4096], 0).unwrap();
        drop(held);
        let until = Instant::now() + Duration::from_secs(5);
        while Loops::new().bound_to(&l.img).unwrap().len() > 1 && Instant::now() < until {
            std::thread::sleep(POLL);
        }
    });
    assert!(e.unwrap_err().to_string().contains("open for writing"));
    let e = after("opened", |l, _| drop(rw(&l.img)));
    assert!(e.unwrap_err().to_string().contains("open for writing"));
    let e = after("replaced", |l, _| {
        std::fs::rename(&l.img, l.dir.join("old")).unwrap();
        std::fs::write(&l.img, b"new").unwrap();
    });
    assert!(e.unwrap_err().to_string().contains("no longer the same"));
    let e = after("table", |l, _| {
        dm::fail(&l.place.frozen(&l.id), 16 * MB as u64 / 512).unwrap()
    });
    assert!(e.unwrap_err().to_string().contains("not as it was made"));
}

#[test]
#[ignore = "needs root: loops and dm"]
fn a_full_area_costs_the_copy_and_not_the_app() {
    let mut lab = Lab::new("full");
    lab.place.area_max = MB as u64;
    let d = lab.devices();
    lab.there(&d).unwrap();
    lab.write(5, 0, 8 * MB);
    assert!(view(&d).is_err());
    assert!(d.still_exact().unwrap_err().to_string().contains("lost"));
    d.drop_frozen().unwrap();
    let mut all = vec![0u8; 8 * MB];
    lab.vm.as_ref().unwrap().read_exact_at(&mut all, 0).unwrap();
    assert!(all.iter().all(|b| *b == 5));
}

/// Another process that has loop A open: the move there is void, and the way back begins only once
/// that loop is gone.
#[test]
#[ignore = "needs root: loops and dm"]
fn a_loop_that_does_not_go_voids_the_move() {
    let mut lab = Lab::new("held");
    let d = lab.devices();
    let other = rw(&lab.a);
    let e = lab.there(&d).unwrap_err();
    assert!(matches!(e, SubstrateError::LoopHeld { .. }), "{e}");
    assert!(d.open_frozen().is_err());
    d.void("the move there");
    d.drop_frozen().unwrap();
    assert!(d.back(&lab.doubt()).is_err());
    drop(other);
    let until = Instant::now() + Duration::from_secs(5);
    while d.back(&lab.doubt()).is_err() {
        assert!(Instant::now() < until);
        std::thread::sleep(POLL);
    }
}

#[test]
#[ignore = "needs root: loops and dm"]
fn no_move_with_a_third_loop_or_a_page_on_the_next_device() {
    let lab = Lab::new("third");
    let doubt = lab.doubt();
    let d = lab.devices();
    let third = lab.bind();
    assert!(d.there(&lab.a, &lab.doubt()).is_err());
    drop(third);
    let until = Instant::now() + Duration::from_secs(5);
    let step = loop {
        match d.there(&lab.a, &doubt) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < until, "{e}"),
        }
        std::thread::sleep(POLL);
    };
    step.ready().unwrap();
    rw(d.node()).read_exact_at(&mut [0; 4096], 8 << 20).unwrap();
    // Kept: the last to close a device drops its pages, and the step has it open.
    let e = step.ready().unwrap_err().to_string();
    assert!(e.contains("cached"), "{e}");
}

#[test]
#[ignore = "needs root: loops and dm"]
fn a_sleeping_disk_is_frozen_once_its_last_loop_is_gone() {
    let mut lab = Lab::new("asleep");
    let d = lab.devices();
    assert!(d.freeze_asleep().is_err(), "somebody has loop A");
    lab.write(4, 0, MB);
    lab.vm = None;
    let until = Instant::now() + Duration::from_secs(5);
    while d.freeze_asleep().is_err() {
        assert!(Instant::now() < until);
        std::thread::sleep(POLL);
    }
    let v = view(&d).unwrap();
    assert!(v[..MB].iter().all(|b| *b == 4) && v[MB..].iter().all(|b| *b == 1));
    d.still_exact().unwrap();
    // Woken during the copy, it runs on the live device.
    lab.vm = Some(rw(d.node()));
    lab.write(6, 0, MB);
    assert!(view(&d).unwrap() == v);
    d.still_exact().unwrap();
}

fn sh(c: String) {
    let done = std::process::Command::new("sh").arg("-c").arg(&c).status();
    assert!(done.unwrap().success(), "{c}");
}

/// A lab whose image is sparse on a small tmpfs, so that filling that one fails its write-back.
fn on_a_small_disk(tag: &str, test: impl FnOnce(&mut Lab)) {
    let id = format!("{}{tag}-{}", prefix(), std::process::id());
    let dir = PathBuf::from("/var/tmp").join(&id);
    let areas = PathBuf::from("/var/tmp").join(format!("{id}-areas"));
    std::fs::create_dir(&dir).unwrap();
    sh(format!(
        "mount -t tmpfs -o size=20M jkdm-tmpfs {}",
        dir.display()
    ));
    let img = dir.join(format!("{id}.img"));
    let sparse = File::create(&img).unwrap();
    sparse.set_len(16 * MB as u64).unwrap();
    drop(sparse);
    let place = Place {
        prefix: prefix(),
        ..Place::new(&areas)
    };
    let mut lab = Lab {
        dir: dir.clone(),
        img,
        id,
        place,
        a: PathBuf::new(),
        vm: None,
    };
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (a, held) = lab.bind();
        lab.vm = Some(rw(&a));
        lab.a = a;
        drop(held);
        test(&mut lab);
    }));
    drop(lab);
    let (dir, areas) = (dir.display(), areas.display());
    sh(format!(
        "sleep 1; umount {dir}; rmdir {dir}; rm -rf {areas} {areas}.doubt*"
    ));
    ran.unwrap();
}

fn fill(lab: &Lab) {
    let full = lab.dir.join("fill");
    sh(format!(
        "dd if=/dev/zero of={} bs=4k 2>/dev/null; true",
        full.display()
    ));
}

/// The host's disk is full when the app's write is written back, and only we have seen it. The app
/// must stay on the device whose descriptor still owes it the error, however often a move is tried.
#[test]
#[ignore = "on-box: needs root, loops and dm"]
fn a_failed_write_bars_every_later_move() {
    for way in ["there", "back"] {
        on_a_small_disk(&format!("err{way}"), |lab| {
            let doubt = lab.doubt();
            let mut d = lab.devices();
            if way == "back" {
                lab.there(&d).unwrap();
                d.drop_frozen().unwrap();
            }
            fill(lab);
            let vm = lab.vm.as_ref().unwrap();
            vm.write_all_at(&[7; 4096], 8 << 20).unwrap();
            for again in 0..3 {
                let e = match way {
                    "back" => d.back(&doubt).err(),
                    _ => d.there(&lab.a, &doubt).err(),
                };
                assert!(
                    matches!(e, Some(SubstrateError::WriteLost(_))),
                    "{way} {again}: {e:?}"
                );
                if again == 1 && way == "there" {
                    // A later copy.
                    d.remove().unwrap();
                    drop(d);
                    std::fs::remove_file(lab.dir.join("fill")).unwrap();
                    d = lab.devices();
                }
            }
            assert!(vm.sync_all().is_err(), "{way}: the app is told");
            // Booted anew, it owes nothing.
            Doubt::new(lab.place.areas.with_extension("doubt"), "the next vm")
                .check()
                .unwrap();
            lab.vm = None;
            d.remove().unwrap();
        });
    }
}

/// The write-back fails and ends between the look before the pause and the pause: no page is left to
/// count, and only the pause's push can tell.
#[test]
#[ignore = "needs root: loops and dm"]
fn a_write_lost_before_the_pause_is_told_by_its_push() {
    for way in ["there", "back"] {
        on_a_small_disk(&format!("late{way}"), |lab| {
            let doubt = lab.doubt();
            let d = lab.devices();
            if way == "back" {
                lab.there(&d).unwrap();
                d.drop_frozen().unwrap();
            }
            let step: Box<dyn Fn() -> Result<()> + '_> = if way == "back" {
                let s = d.back(&doubt).unwrap();
                Box::new(move || s.ready())
            } else {
                let s = d.there(&lab.a, &doubt).unwrap();
                Box::new(move || s.ready())
            };
            fill(lab);
            let vm = lab.vm.as_ref().unwrap();
            vm.write_all_at(&[7; 4096], 8 << 20).unwrap();
            // Only started: a wait would take the error from this descriptor, and an fsync from all.
            // SAFETY: the descriptor is open.
            let rc =
                unsafe { libc::sync_file_range(vm.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE) };
            assert_eq!(rc, 0);
            let until = Instant::now() + CLOSE_WAIT;
            while pages(vm).unwrap().unwritten != 0 {
                assert!(Instant::now() < until, "{way}: the write-back doesn't end");
                std::thread::sleep(POLL);
            }
            for again in 0..2 {
                let said = step();
                assert!(
                    matches!(said, Err(SubstrateError::WriteLost(_))),
                    "{way} {again}: {said:?}"
                );
            }
            assert!(vm.sync_all().is_err(), "{way}: it was lost");
            drop(step);
            lab.vm = None;
            d.remove().unwrap();
        });
    }
}

/// Told apart from a failure: whoever came first was in the right.
#[test]
fn a_cancelled_preparation_gave_way() {
    let cancel = Cancel::default();
    assert!(matches!(cancel.take(), Err(SubstrateError::Backend(_))));
    cancel.cancel();
    assert!(matches!(cancel.take(), Err(SubstrateError::CopyGaveWay)));
}

/// Whoever stops or attaches a disk whose copy is prepared and waits for the lock waits for nobody.
#[test]
#[ignore = "on-box: needs root and loops"]
fn a_parked_preparation_goes_with_its_cancel() {
    let lab = Lab::new("park");
    let c = Cancel::default();
    let prepare = || Prepared::new(&lab.place, &lab.id, &lab.img, &c).unwrap();
    c.park(prepare()).unwrap();
    drop(c.take().unwrap());
    c.park(prepare()).unwrap();
    c.cancel();
    assert!(
        !lab.place.area(&lab.id).exists(),
        "dropped by the canceller"
    );
    assert!(c.take().is_err());
    let late = Prepared::new(&lab.place, &lab.id, &lab.img, &Cancel::default()).unwrap();
    assert!(c.park(late).is_err());
    assert!(!lab.place.area(&lab.id).exists());
}
