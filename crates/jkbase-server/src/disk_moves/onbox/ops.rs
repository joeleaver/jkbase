//! What the server's own operations on an app do while its disk is being copied, at every phase of
//! the copy, with a real Firecracker. Everything confirmed is there afterwards, there is never a
//! second Firecracker, the copy is exact or refused, and nothing of it is left. Prints how long each
//! operation took.
//!
//! Run as `onbox.rs` says, with the filter `ops`, inside a network namespace made for it
//! (`ip netns add jkdm-net`): the bridge and the TAPs have the names every server uses.

mod lab;

use super::real_vm::sh;
use crate::hibernate::hibernate_project;
use crate::platform::VmLifecycle;
use crate::self_fence::self_fence_project;
use crate::teardown::force_stop_and_cleanup;
use crate::vm_retire::take_running;
use lab::{LOST, Lab, PHASES, Phase};
use std::time::Instant;

fn timed(op: impl FnOnce()) -> u128 {
    let begun = Instant::now();
    op();
    begun.elapsed().as_millis()
}

fn hibernate(lab: &Lab) {
    let lock = lab.lock();
    let p = &lab.planes;
    let done = hibernate_project(&lock, &p.platform, &p.routing, &p.shipper, None, None);
    lab.rt.block_on(done);
    assert_eq!(lab.state(), Some(VmLifecycle::Hibernated));
}

fn wake(lab: &Lab) {
    let up = crate::vm_ops::wake(lab.planes.clone(), &lab.id);
    if let Err(e) = lab.rt.block_on(up) {
        panic!("no wake: {e:?}");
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

/// The host can't store what the guest wrote, and the guest goes to sleep on it. Awake, it has heard of
/// every write that is lost, or it is booted anew from what its disk has: it never runs on with a
/// memory that believes in more than the disk holds. Only for a VM on a copy's live device: going to
/// sleep on its own loop, copy or not, nobody looks whether the loop's last pages could be written.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a netns"]
fn a_hibernation_after_a_write_was_lost() {
    let Some(lab) = Lab::new(LOST) else { return };
    let full = lab.dir.join("data-disks/full");
    for phase in [
        Phase::Moved,
        Phase::Dropped,
        Phase::None,
        Phase::None,
        Phase::None,
    ] {
        let copy = lab.copy_at(phase);
        let boot = lab.get("boot");
        // The guest's next new block finds no room.
        sh(&format!("dd if=/dev/zero of={} bs=64k", full.display()));
        std::thread::sleep(std::time::Duration::from_millis(300));
        let heard = lab.confirmed();
        lab.returning(phase, &copy, || hibernate(&lab));
        std::fs::remove_file(&full).unwrap();
        let kept = has_snapshot(&lab);
        wake(&lab);
        let same = lab.get("boot") == boot;
        assert_eq!(same, kept, "{phase:?}");
        let told = lab.get("bad");
        if same && told.is_empty() {
            // Every file is read back within this many.
            lab.wait_for(heard + 45);
            let bad = lab.get("bad");
            assert!(
                !bad.contains("stale"),
                "{phase:?}, {heard} confirmed: {bad}"
            );
        }
        if !same {
            let found: usize = lab.get("found").parse().unwrap();
            assert!(
                found >= heard,
                "{phase:?}: {heard} confirmed, {found} found"
            );
        }
        eprintln!(
            "[ops] lost {phase:?}: memory kept {kept}, told {}",
            !told.is_empty()
        );
        let gone = crate::vm_ops::teardown(lab.planes.clone(), lab.id.clone());
        lab.rt.block_on(gone).unwrap();
        lab.finish();
        lab.plat(|p| p.store.delete_project(&lab.id)).unwrap();
        lab.create();
    }
}
