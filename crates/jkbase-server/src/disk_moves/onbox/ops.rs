//! What the server's own operations on an app do while its disk is being copied, at every phase of
//! the copy, with a real Firecracker. Everything confirmed is there afterwards, there is never a
//! second Firecracker, the copy is exact or refused, and nothing of it is left. Prints how long each
//! operation took.
//!
//! Run as `onbox.rs` says, with the filter `ops`, inside a network namespace made for it
//! (`ip netns add jkdm-net`): the bridge and the TAPs have the names every server uses.
//! `JKDM_MEM_TMPFS=1` keeps the memory of sleeping VMs on a tmpfs, up to 7 GB.

mod handover;
mod lab;

use super::real_vm::sh;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::hibernate::{Why, hibernate_project};
use crate::platform::VmLifecycle;
use crate::self_fence::self_fence_project;
use crate::teardown::{force_stop_and_cleanup, reap_dedicated_db};
use crate::vm_retire::take_running;
use jkbase_control::api::DbDropOutcome;
use jkbase_substrate::disk_copy::has_open;
use lab::{LOST, Lab, PHASES, Phase};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Weak;
use std::time::{Duration, Instant};

fn timed(op: impl FnOnce()) -> u128 {
    let begun = Instant::now();
    op();
    begun.elapsed().as_millis()
}

fn sleep(lab: &Lab, why: Why<'_>) {
    let lock = lab.lock();
    let p = &lab.planes;
    let done = hibernate_project(&lock, &p.platform, &p.routing, &p.shipper, why);
    lab.rt.block_on(done);
}

fn hibernate(lab: &Lab) {
    sleep(lab, Why::MustStop);
    assert_eq!(lab.state(), Some(VmLifecycle::Hibernated));
}

fn wake(lab: &Lab) {
    let up = crate::vm_ops::wake(lab.planes.clone(), &lab.id);
    if let Err(e) = lab.rt.block_on(up) {
        panic!("no wake: {e:?}");
    }
}

/// What the kernel logs from now on.
struct Kmsg(File);

impl Kmsg {
    fn from_now() -> Self {
        let mut log = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/kmsg")
            .unwrap();
        log.seek(SeekFrom::End(0)).unwrap();
        Self(log)
    }

    /// Until the kernel failed to write to `loop_dev`, under `live`. Only started and read about here:
    /// whoever waits for the write on the device is told of the error in the hibernation's place.
    fn wait_for_a_lost_write(&mut self, live: &Path, loop_dev: &Path) {
        let name = loop_dev.file_name().unwrap().to_string_lossy();
        let failed = format!("error, dev {name},");
        let live = File::open(live).unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        let mut line = [0; 8192];
        loop {
            match self.0.read(&mut line) {
                Ok(n) => {
                    let said = String::from_utf8_lossy(&line[..n]);
                    if said.contains(&failed) && said.contains("(WRITE)") {
                        return;
                    }
                }
                // Lines were overwritten before we came to them.
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "no write to {name} failed");
                    // SAFETY: the descriptor is open; no memory is passed.
                    let begun = unsafe {
                        libc::sync_file_range(live.as_raw_fd(), 0, 0, libc::SYNC_FILE_RANGE_WRITE)
                    };
                    assert_eq!(begun, 0, "{}", std::io::Error::last_os_error());
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("the kernel's log: {e}"),
            }
        }
    }
}

fn has_snapshot(lab: &Lab) -> bool {
    lab.plat(|p| p.store.get_snapshot_meta(&lab.id).unwrap().is_some())
}

/// Asleep with its memory whatever the copy is at, and awake again as the same VM.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_hibernation_and_its_wake() {
    let Some(lab) = Lab::new("hib") else { return };
    for phase in PHASES {
        let copy = lab.copy_at(phase);
        let (boot, heard) = (lab.get("boot"), lab.confirmed());
        // As before an idle sleep, also from a copy's live device.
        let reader = lab.plat(|p| p.vms[&lab.id].memory_reader()).unwrap();
        reader.flush_drives(&|| false).unwrap();
        let slept = timed(|| lab.returning(phase, &copy, || hibernate(&lab)));
        assert!(has_snapshot(&lab), "{phase:?}: no memory snapshot");
        let judged = lab.judge(&copy);
        let woke = timed(|| wake(&lab));
        assert!(lab.assert_up(&boot, heard), "{phase:?}: a cold boot");
        assert_eq!(lab.on_live(), phase == Phase::Moved, "{phase:?}");
        eprintln!("[ops] hibernate {phase:?}: {slept} ms, wake {woke} ms, copy {judged}");
        lab.finish();
        lab.assert_up(&boot, heard);
    }
}

/// Wanted again when it is on the copier's loop already: the same VM runs on there, and the copy, which
/// misses what it writes from now on, is refused.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_sleep_called_off_after_its_switch() {
    let Some(lab) = Lab::new("off") else { return };
    let copy = lab.copy_at(Phase::Moved);
    let (boot, heard) = (lab.get("boot"), lab.confirmed());
    let (loop_b, pid) = (lab.recorded(), lab.fc().unwrap().pid);
    let called_off = std::thread::scope(|s| {
        let caller = s.spawn(|| {
            let until = Instant::now() + Duration::from_secs(30);
            while !has_open(pid, &loop_b).unwrap_or(false) {
                if Instant::now() > until {
                    return false;
                }
                std::thread::sleep(Duration::from_micros(200));
            }
            lab.plat(|p| p.sleeps.call_off(&lab.id));
            true
        });
        sleep(&lab, Why::Idle { held: &|_| false });
        caller.join().unwrap()
    });
    assert!(called_off, "it never switched");
    assert_eq!(
        lab.state(),
        Some(VmLifecycle::Running),
        "called off too late"
    );
    assert!(!lab.on_live());
    let d = lab.copies().devices(&lab.id).unwrap();
    assert!(d.open_frozen().is_err() && d.still_exact().is_err());
    // Not only refused: nothing keeps what the app overwrites any more.
    let table = sh(&format!("dmsetup table '{}'", lab.place.frozen(&lab.id)));
    assert!(!table.contains("snapshot"), "{table}");
    assert!(!lab.place.area(&lab.id).exists());
    drop(d);
    assert!(lab.assert_up(&boot, heard), "a cold boot");
    drop(copy);
    lab.finish();
    lab.assert_up(&boot, heard);
}

/// The app wakes from its memory while a copy that began in its sleep is at work.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_wake_during_a_copy_of_a_sleeping_app() {
    let Some(lab) = Lab::new("wake") else { return };
    for phase in PHASES {
        if phase == Phase::Returning {
            // A sleeping app has no way back.
            continue;
        }
        let (boot, heard) = (lab.get("boot"), lab.confirmed());
        hibernate(&lab);
        let copy = lab.copy_at(phase);
        let woke = timed(|| wake(&lab));
        assert!(lab.assert_up(&boot, heard), "{phase:?}: a cold boot");
        assert_eq!(lab.on_live(), phase == Phase::Moved, "{phase:?}");
        let judged = lab.judge(&copy);
        eprintln!("[ops] wake {phase:?}: {woke} ms, copy {judged}");
        lab.finish();
        lab.assert_up(&boot, heard);
    }
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_deploy() {
    let Some(lab) = Lab::new("dep") else { return };
    for phase in PHASES {
        let copy = lab.copy_at(phase);
        let (boot, heard) = (lab.get("boot"), lab.confirmed());
        let took = timed(|| lab.returning(phase, &copy, || lab.deploy()));
        assert!(!lab.assert_up(&boot, heard), "{phase:?}: not deployed");
        assert_eq!(lab.on_live(), phase == Phase::Moved, "{phase:?}");
        let judged = lab.judge(&copy);
        eprintln!("[ops] deploy {phase:?}: {took} ms, copy {judged}");
        lab.finish();
        lab.assert_up(&boot, heard);
    }
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_stop() {
    let Some(lab) = Lab::new("stop") else { return };
    for phase in PHASES {
        let copy = lab.copy_at(phase);
        let (boot, heard) = (lab.get("boot"), lab.confirmed());
        let stop = || {
            let lock = lab.lock();
            let vm = lab.plat(|p| take_running(p, &lock));
            let done = force_stop_and_cleanup(&lock, &lab.planes.platform, vm);
            lab.rt.block_on(done);
        };
        let took = timed(|| lab.returning(phase, &copy, stop));
        let judged = lab.judge(&copy);
        let woke = timed(|| wake(&lab));
        assert!(!lab.assert_up(&boot, heard), "{phase:?}: never stopped");
        eprintln!("[ops] stop {phase:?}: {took} ms, cold boot {woke} ms, copy {judged}");
        lab.finish();
        lab.assert_up(&boot, heard);
    }
}

/// The lease is lost: another host may write the disk from now on, so the copy is refused.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_self_fence() {
    let Some(lab) = Lab::new("fence") else { return };
    for phase in PHASES {
        let copy = lab.copy_at(phase);
        let (boot, heard) = (lab.get("boot"), lab.confirmed());
        let lost = lab.plat(|p| p.disk_tokens[&lab.id].clone());
        let pid = lab.fc().unwrap().pid;
        let fence = || {
            // The loop comes again while an operation has the VM.
            while lab.plat(|p| p.disk_tokens.contains_key(&lab.id)) {
                let (p, r) = (&lab.planes.platform, &lab.planes.routing);
                lab.rt.block_on(self_fence_project(p, r, &lab.id, &lost));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let took = timed(|| lab.returning(phase, &copy, fence));
        assert!(!std::path::Path::new(&format!("/proc/{pid}/exe")).exists());
        let judged = lab.judge(&copy);
        assert_ne!(judged, "exact", "{phase:?}");
        wake(&lab);
        assert!(!lab.assert_up(&boot, heard), "{phase:?}: never fenced");
        eprintln!("[ops] fence {phase:?}: {took} ms, copy {judged}");
        lab.finish();
        lab.assert_up(&boot, heard);
    }
}

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_delete() {
    let Some(lab) = Lab::new("del") else { return };
    for phase in PHASES {
        let copy = lab.copy_at(phase);
        let delete = || {
            let gone = crate::vm_ops::teardown(lab.planes.clone(), lab.id.clone());
            lab.rt.block_on(gone).unwrap();
        };
        let took = timed(|| lab.returning(phase, &copy, delete));
        assert!(!lab.img().exists() && lab.fc().is_none(), "{phase:?}");
        let judged = lab.judge(&copy);
        assert_ne!(judged, "exact", "{phase:?}");
        eprintln!("[ops] delete {phase:?}: {took} ms, copy {judged}");
        lab.finish();
        lab.plat(|p| p.store.delete_project(&lab.id)).unwrap();
        lab.create();
    }
}

/// A copy of a sleeping disk has its lease. A delete or a database's drop takes it over, and nobody has
/// it afterwards.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn the_lease_of_a_sleeping_disk_is_given_back_with_the_disk() {
    let Some(lab) = Lab::new("lease") else { return };
    for database in [false, true] {
        hibernate(&lab);
        let copy = lab.copy_at(Phase::Moved);
        assert_eq!(lab.copies().leases().len(), 1);
        if database {
            // It looks only at the VM that it has the lock of.
            let lock = lab.lock();
            let done = reap_dedicated_db(&lab.id, &lock, &lab.planes.platform);
            let done = lab.rt.block_on(done).unwrap();
            assert!(matches!(done, DbDropOutcome::Dropped));
        } else {
            let gone = crate::vm_ops::teardown(lab.planes.clone(), lab.id.clone());
            lab.rt.block_on(gone).unwrap();
        }
        assert!(!lab.img().exists());
        assert_ne!(lab.judge(&copy), "exact");
        let (lease, tokens) = lab.plat(|p| (p.lease.clone(), p.disk_tokens.len()));
        let held = lease.is_held(&lab.id, "another", DISK_LEASE_TTL);
        assert!(!lab.rt.block_on(held).unwrap(), "database: {database}");
        assert_eq!(tokens, 0);
        lab.finish();
        lab.plat(|p| p.store.delete_project(&lab.id)).unwrap();
        lab.create();
    }
}

/// The host can't store what the guest wrote through a copy's live device, and the guest goes to sleep.
/// Its memory believes in more than the disk holds, so it isn't kept: the app is booted anew. Going to
/// sleep on its own loop, copy or not, nobody looks whether the loop's last pages could be written.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_hibernation_after_a_write_was_lost() {
    let Some(lab) = Lab::new(LOST) else { return };
    let full = lab.dir.join("data-disks/full");
    for phase in [Phase::Moved, Phase::Dropped] {
        let copy = lab.copy_at(phase);
        let boot = lab.get("boot");
        let mut log = Kmsg::from_now();
        // The guest's next new block finds no room. Those it has already do, so wait for one.
        sh(&format!("dd if=/dev/zero of={} bs=64k", full.display()));
        let d = copy.d.as_ref().and_then(Weak::upgrade).unwrap();
        log.wait_for_a_lost_write(d.node(), d.loop_dev());
        drop(d);
        let took = timed(|| hibernate(&lab));
        assert!(!has_snapshot(&lab), "{phase:?}: its memory was kept");
        std::fs::remove_file(&full).unwrap();
        wake(&lab);
        assert_ne!(lab.get("boot"), boot);
        eprintln!("[ops] lost {phase:?}: {took} ms, no memory kept");
        let gone = crate::vm_ops::teardown(lab.planes.clone(), lab.id.clone());
        lab.rt.block_on(gone).unwrap();
        lab.finish();
        lab.plat(|p| p.store.delete_project(&lab.id)).unwrap();
        lab.create();
    }
}
