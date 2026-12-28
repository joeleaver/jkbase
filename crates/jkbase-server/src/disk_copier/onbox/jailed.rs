//! The same with a jailed Firecracker, as a mail VM's is: its node in the jail and the loops this server
//! holds follow it. Needs a network of its own for the TAP: `tools/onbox-ns.sh <test-bin> --ignored
//! --nocapture --test-threads 1 jailed`, with the variables of `disk_moves/onbox.rs`.

mod moves;
mod slow;
mod world;

use super::*;
use crate::disk_moves::onbox::{ms, read_frozen, worst};
use crate::disk_moves::{Moved, Step, back};
use world::{Jailed, LEN, Trip, adopt, server};

const POINTS: [&str; 14] = [
    "prepared",
    "built",
    "there Recorded",
    "there Paused",
    "there Ready",
    "there Moved",
    "there Alone",
    "there",
    "dropped",
    "back Paused",
    "back Ready",
    "back Moved",
    "back",
    "removed",
];

/// Of those, the ones at which it holds the VM's I/O.
const HELD: [&str; 7] = [
    "there Paused",
    "there Ready",
    "there Moved",
    "there Alone",
    "back Paused",
    "back Ready",
    "back Moved",
];

/// The server that dies. Not a test of its own.
#[test]
#[ignore = "run by the other test here"]
fn a_server_that_dies() {
    let var = |k: &str| std::env::var(k).ok();
    let (Some(dir), Some(id), Some(point)) = (var("JKDM_DIR"), var("JKDM_ID"), var("JKDM_POINT"))
    else {
        return;
    };
    let die_at = |here: &str| {
        if here == point {
            // SAFETY: no pointers; it ends this process.
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
        }
    };
    let going = |s: Step| die_at(&format!("there {s:?}"));
    let coming = |s: Step| die_at(&format!("back {s:?}"));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let platform = rt.block_on(server(Path::new(&dir)));
    rt.block_on(adopt(&platform, &id));
    let trip = loop {
        let trip = Trip::prepare(&rt, &platform, &id);
        die_at("prepared");
        let d = trip.build();
        die_at("built");
        let m = trip.there(&d, &going);
        drop(d);
        if m.on == On::New {
            break trip;
        }
        eprintln!("[jailed] {point}: again: {m:?}");
        trip.sweep_clear();
    };
    die_at("there");
    let d = trip.devices();
    d.drop_frozen().unwrap();
    die_at("dropped");
    while trip.back(&d, &coming).on != On::New {}
    die_at("back");
    drop(d);
    trip.sweep_clear();
    die_at("removed");
    panic!("still alive after {point}");
}

/// Decides whether a mail VM may be copied while a server can be killed: wherever that is, the VM runs
/// on, and the next server settles, adopts and sweeps it on to the one loop that its record, its node and
/// the server's own hold agree on.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox + a network of its own"]
fn a_server_killed_at_any_step_of_a_jailed_vms_copy() {
    let Some(mut j) = Jailed::boot("k") else {
        return;
    };
    for point in POINTS {
        // Its handle would kill the VM.
        std::mem::forget(j.server_goes());
        let died = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("disk_copier::onbox::jailed::a_server_that_dies")
            .env("JKDM_DIR", &j.dir)
            .env("JKDM_ID", &j.id)
            .env("JKDM_POINT", point)
            .output()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            died.status.signal(),
            Some(libc::SIGKILL),
            "{point}: {died:?}"
        );
        eprint!("{}", String::from_utf8_lossy(&died.stderr));
        // Killed between its mark and the resume it leaves the VM's I/O held, which nobody may forget,
        // not even with the mark gone.
        let marks = format!("ls /run/jkbase-disk-held-{}-*", j.pid);
        let is_held = !sh(&format!("{marks} 2>/dev/null")).is_empty();
        assert_eq!(is_held, HELD.contains(&point), "{point}");
        if point.ends_with("Ready") {
            sh(&format!("rm $({marks})"));
        }
        let on_live = matches!(point, "there Moved" | "there Alone" | "there" | "dropped");
        j.next_server();
        if on_live {
            assert_eq!(j.on_loop(), None, "{point}: adopted off the live device");
        }
        let heard = confirmed(&j.log);
        wait_for(&j.log, heard + 3);
        j.sweep_clear();
        j.assert_right(point);
        wait_for(&j.log, confirmed(&j.log) + 3);
        eprintln!("[jailed] killed at {point:?}: right");
    }
    j.reopen_in_the_jail();
    j.end_and_check();
}
