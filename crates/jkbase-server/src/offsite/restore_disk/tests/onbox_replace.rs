//! On-box: the disk of a VM that runs is replaced, with no restart of the machine. Run as
//! `disk_moves/onbox.rs` says, under `tools/onbox-ns.sh`, with the filter `onbox_replace`.
//!
//! They decide whether the runbook may name `--replace` before the machine's restart. The unit tests
//! have a made-up `/proc` and no loops: only a real kernel says whether a VM's end lets go of its loop,
//! whether the image then has all the guest confirmed, and by what a jailed VM is known.

use super::super::free::Holders;
use super::onbox::{Attached, restored};
use super::*;
use crate::disk_copier::onbox::jailed::world::Jailed;
use crate::disk_copier::onbox::no_harm_done;
use crate::disk_moves::onbox::losetup;
use crate::disk_moves::onbox::real_vm::{boot, check, check_found, confirmed, start, wait_for};
use jkbase_substrate::loops_using;
use std::time::Instant;

#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn a_running_vms_disk_is_replaced_and_its_neighbour_runs_on() {
    // Both names begin alike.
    let (Some(mut real), Some(mut next)) = (boot("free"), boot("free2")) else {
        return;
    };
    let (l, heard) = restored(&mut real);
    let (id, disk) = (real.s.id.clone(), l.disk(&real.s.id));
    // As the server starts it: with its socket in the data directory.
    let run = l.data().join("run");
    let run = run.to_str().unwrap();
    let on = Attached(losetup(&disk));
    let vm = real.rt.block_on(start(&real.s, &on.0, run));
    let (log, fc) = (vm.log_path().to_path_buf(), vm.process().unwrap().pid);
    // More than the copy has, so that the two are told apart.
    wait_for(&log, heard + 60);
    let neighbour = next.vm.process().unwrap().pid;

    let was = disk.metadata().unwrap().ino();
    let replace = ["--project", &id, "--newest", "--replace", "--yes"];
    let out = real.rt.block_on(l.done(&replace));
    assert!(out.contains(&format!("In place: {id}.")), "{out}");
    assert!(!Path::new(&format!("/proc/{fc}/fd/0")).exists(), "it runs");
    let ended = confirmed(&log);
    no_harm_done(&log);
    drop(vm);
    assert!(loops_using(&disk).unwrap().is_empty());
    assert_ne!(disk.metadata().unwrap().ino(), was);
    // The one it had is whole, with all its guest was told is written.
    let kept = l.places(&id).kept().unwrap().remove(0);
    assert_eq!(kept.metadata().unwrap().ino(), was);
    assert!(loops_using(&kept).unwrap().is_empty());
    check(&kept, ended);

    assert_eq!(next.vm.process().unwrap().pid, neighbour);
    wait_for(&next.log, confirmed(&next.log) + 3);
    no_harm_done(&next.log);

    drop(on);
    let on = Attached(losetup(&disk));
    let mut vm = real.rt.block_on(start(&real.s, &on.0, "run-copy"));
    let log = vm.log_path().to_path_buf();
    wait_for(&log, 3);
    check_found(&log, heard);
    let said = String::from_utf8_lossy(&std::fs::read(&log).unwrap()).into_owned();
    let newest = said
        .lines()
        .filter_map(|l| l.trim().strip_prefix("GUEST found ")?.split(' ').nth(1));
    let newest = newest
        .filter_map(|n| n.parse::<usize>().ok())
        .max()
        .unwrap();
    assert!(
        newest < ended,
        "it has the disk from before: {newest} of {ended}"
    );
    no_harm_done(&log);
    real.rt.block_on(vm.stop()).unwrap();
    next.rt.block_on(next.vm.stop()).unwrap();
}

/// A jailed one is known by its cgroup and its root, has its loop open by a node of its own, and leaves
/// it when it ends. The rest of `--mail` is what an app's disk goes through too.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn a_jailed_vm_is_known_and_its_disk_is_let_go() {
    let Some(mut j) = Jailed::boot("fr") else {
        return;
    };
    let vm = j.server_goes();
    let m = Machine::new(&j.dir);
    let project = j.id.strip_suffix(".mail").unwrap().to_string();
    assert!(!loops_using(&j.img).unwrap().is_empty());
    // The server's own hold closes on a thread of its own.
    let until = Instant::now() + Duration::from_secs(10);
    let runs = loop {
        match m.look(&j.id, &j.img) {
            Err(e) if Instant::now() < until => eprintln!("[restore-disk] again: {e:#}"),
            r => break r.unwrap(),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(runs);
    // Its disk is open in a process that isn't the project's app.
    let e = m.look(&project, &j.img).unwrap_err().to_string();
    assert!(e.contains(&format!("process {}", j.pid)), "{e}");
    // Nor is it a VM of another data directory. What holds the disk isn't known there either.
    let elsewhere = tempfile::tempdir().unwrap();
    assert!(Machine::new(elsewhere.path()).look(&j.id, &j.img).is_err());

    wait_for(&j.log, confirmed(&j.log) + 3);
    j.rt.block_on(m.end(&j.id)).unwrap();
    let heard = confirmed(&j.log);
    j.rt.block_on(m.release(&j.img)).unwrap();
    assert!(loops_using(&j.img).unwrap().is_empty());
    check(&j.img, heard);
    no_harm_done(&j.log);
    assert!(!m.look(&j.id, &j.img).unwrap());
    drop(vm);
}
