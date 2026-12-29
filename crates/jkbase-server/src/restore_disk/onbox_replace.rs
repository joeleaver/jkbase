//! On-box: the disk of a VM that runs is replaced, with no restart of the machine. Run as
//! `disk_moves/onbox.rs` says, under `tools/onbox-ns.sh`, with the filter `onbox_replace`.
//!
//! They decide whether the runbook may name `--replace` before the machine's restart. The unit tests
//! have a made-up `/proc` and no loops: only a real kernel says whether a VM's end lets go of its loop,
//! whether the image then has all the guest confirmed, and by what a jailed VM is known.

use super::Machine;
use super::onbox::{Attached, restored};
use crate::disk_copier::onbox::jailed::world::Jailed;
use crate::disk_copier::onbox::no_harm_done;
use crate::disk_moves::onbox::prefix;
use crate::disk_moves::onbox::real_vm::{boot, check, check_found, confirmed, sh, start, wait_for};
use jkbase_offsite::restore_disk::free::{Holders, OpenElsewhere};
use jkbase_substrate::loops_using;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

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
    let on = Attached::to(&disk);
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
    let kept = l.kept_files(&id).remove(0);
    assert_eq!(kept.metadata().unwrap().ino(), was);
    assert!(loops_using(&kept).unwrap().is_empty());
    check(&kept, ended);

    assert_eq!(next.vm.process().unwrap().pid, neighbour);
    wait_for(&next.log, confirmed(&next.log) + 3);
    no_harm_done(&next.log);

    drop(on);
    let on = Attached::to(&disk);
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

    // Its disk is deleted under it: the command names the device, and what the runbook then has typed
    // finds the VM on it, and leaves a whole copy.
    // It counts anew: every file must be of this run, or the ones from before look newer.
    wait_for(&log, newest + 41);
    std::fs::remove_file(&disk).unwrap();
    let r = real.rt.block_on(l.run(&replace));
    let names = format!("in use ({})", on.0.display());
    assert!(r.code == 1 && r.err.contains(&names), "{}", r.err);
    let fc = vm.process().unwrap().pid;
    let saved = real.s.dir.join("saved");
    let book = Runbook::of(&id, fc, &on.0, &saved);
    book.look();
    let held = book.save(&log);
    sh(&format!("kill -CONT {fc}"));
    check(&saved.join(format!("{id}.img")), held);
    real.rt.block_on(vm.stop()).unwrap();
    next.rt.block_on(next.vm.stop()).unwrap();
}

/// The commands of `docs/restore-control.md` for a deleted disk, run as they stand there.
struct Runbook {
    text: String,
    dev: String,
    pid: u32,
    /// What its placeholders stand for.
    means: Vec<(&'static str, String)>,
}

impl Runbook {
    fn of(id: &str, pid: u32, dev: &Path, saved: &Path) -> Self {
        let text = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/restore-control.md");
        let dev = dev.display().to_string();
        let n = dev.strip_prefix("/dev/loop").unwrap().to_string();
        let above = saved.parent().unwrap().display().to_string();
        Self {
            text: std::fs::read_to_string(text).unwrap(),
            dev,
            pid,
            means: vec![
                ("<the directory that the new one goes in>", above),
                ("<another path>", saved.display().to_string()),
                ("<id>", id.into()),
                ("<pid>", pid.to_string()),
                ("<n>", n),
            ],
        }
    }

    /// Run `cmd`, whose lines are the text's; returns all it said.
    fn typed(&self, cmd: &str) -> String {
        for line in cmd.lines() {
            assert!(self.text.contains(line), "not in the runbook: {line}");
        }
        let fill = |c: String, (from, to): &(&str, String)| c.replace(from, to);
        let cmd = self.means.iter().fold(cmd.to_string(), fill);
        let said = sh(&cmd);
        eprintln!("[runbook] {cmd}\n{said}");
        said
    }

    /// All that it wants seen before anything is copied.
    fn look(&self) {
        let deleted = self.typed(r"sudo losetup -a | grep '\.img.*(deleted)'");
        let ours = format!("/{}.img", self.means[2].1);
        let ours: Vec<_> = deleted.lines().filter(|l| l.contains(&ours)).collect();
        assert_eq!(ours.len(), 1, "{deleted}");
        assert!(ours[0].starts_with(&format!("{}:", self.dev)), "{deleted}");

        let vms = self.typed(r"pgrep -af '/<id>/firecracker\.sock'");
        assert_eq!(vms.lines().count(), 1, "{vms}");
        assert!(vms.starts_with(&format!("{} ", self.pid)), "{vms}");

        let open = self.typed("sudo ls -lL /proc/<pid>/fd | grep '^b'");
        let (n, words) = (&self.means[4].1, open.split_whitespace());
        let on = words.clone().zip(words.skip(1));
        assert!(on.clone().any(|(a, b)| a == "7," && b == n), "{open}");

        assert_eq!(self.typed("ls /sys/block/loop<n>/holders"), "");
    }

    /// Save the disk; returns how much the guest had been told is written once it was held.
    fn save(&self, log: &Path) -> usize {
        let size = self.typed("sudo blockdev --getsize64 /dev/loop<n>");
        let on = self.typed("df -hT <the directory that the new one goes in>");
        assert!(!on.contains("tmpfs"), "{on}");
        assert_eq!(self.typed("sudo mkdir -m 700 <another path>"), "");
        assert_eq!(self.typed("sudo kill -STOP <pid>"), "");
        std::thread::sleep(Duration::from_millis(200));
        let held = confirmed(log);
        let said = self.typed(
            "sudo dd if=/dev/loop<n> of=<another path>/<id>.img bs=4M conv=sparse,fsync status=progress &&\n    \
             sudo cmp /dev/loop<n> <another path>/<id>.img && echo same",
        );
        assert!(said.lines().any(|l| l == "same"), "{said}");
        assert_eq!(confirmed(log), held, "it ran on");
        let copy = format!("{}/{}.img", self.means[1].1, self.means[2].1);
        let copied = std::fs::metadata(copy).unwrap().len();
        assert_eq!(size.trim().parse(), Ok(copied));
        held
    }
}

/// Whoever has the disk and is no VM: a mount and another device claim it and are no process's, so only
/// the claim shows them. No VM here.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_disk_somebody_works_on_is_refused() {
    let dir = tempfile::Builder::new()
        .prefix(prefix())
        .tempdir_in("/var/tmp")
        .unwrap();
    let (id, img) = ("claimed", dir.path().join("claimed.img"));
    let at = dir.path().join("mnt");
    std::fs::create_dir(&at).unwrap();
    std::fs::File::create(&img)
        .unwrap()
        .set_len(16 << 20)
        .unwrap();
    sh(&format!("mkfs.ext4 -q {}", img.display()));
    let on = Attached::to(&img);
    let dev = on.0.display();
    let m = Machine::new(dir.path());
    // udev looks into a new loop.
    let free = |what: &str| {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            match m.look(id, &img) {
                Err(e) if e.is::<OpenElsewhere>() && Instant::now() < until => {}
                r => break assert!(!r.unwrap(), "{what}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let refused = |what: &str| {
        let e = m.look(id, &img).unwrap_err();
        assert!(!e.is::<OpenElsewhere>(), "{what}: {e:#}");
        assert!(e.to_string().contains("is mounted, or under"), "{e:#}");
    };
    free("nobody has it");
    sh(&format!("mount -o ro {dev} {}", at.display()));
    refused("mounted");
    sh(&format!("umount {}", at.display()));
    free("unmounted");
    let over = format!("{}claimed-{}", prefix(), std::process::id());
    sh(&format!(
        "dmsetup create {over} --table '0 32768 linear {dev} 0'"
    ));
    let seen = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| refused("mapped")));
    sh(&format!("dmsetup remove --retry {over}"));
    seen.unwrap();
    free("unmapped");

    let open = std::fs::File::open(&on.0).unwrap();
    let e = m.look(id, &img).unwrap_err();
    assert!(e.is::<OpenElsewhere>(), "{e:#}");
    let me = format!("process {}", std::process::id());
    assert!(e.to_string().contains(&me), "{e:#}");
    drop(open);
    free("closed");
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
