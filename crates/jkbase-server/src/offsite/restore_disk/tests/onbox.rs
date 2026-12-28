//! On-box: the rehearsal. Run as `disk_moves/onbox.rs` says, with the filter `restore_disk`.

use super::super::super::disk_copy::Devices;
use super::*;
use crate::disk_copier::DiskCopier;
use crate::disk_copier::onbox::{adopted, cleared, no_harm_done, write_record};
use crate::disk_moves::onbox::losetup;
use crate::disk_moves::onbox::real_vm::{Real, boot, check_found, confirmed, start, wait_for};
use jkbase_common::vm_role::VmRole;
use std::sync::Arc;

/// The loop of a restored disk, and that disk; it goes with the test, after the VM on it.
pub(super) struct Attached(pub(super) PathBuf, PathBuf);

impl Attached {
    pub(super) fn to(disk: &Path) -> Self {
        Self(losetup(disk), disk.into())
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        // The command may have released it: its number can be anybody's by now.
        let on = jkbase_substrate::loops_using(&self.1).unwrap_or_default();
        if !on.iter().any(|l| Path::new(l) == self.0) {
            return;
        }
        let _ = std::process::Command::new("losetup")
            .arg("-d")
            .arg(&self.0)
            .status();
    }
}

/// Decides whether `restore-disk` can be relied on, and so whether disk backups may be turned on: the
/// disk of an app that never stops writing, copied by the job while it runs, is put by the command onto
/// an empty machine, and a guest that boots on it finds all that was confirmed before the copy. And
/// whether the command's refusal is enough to keep `--replace` off a disk whose VM still runs.
///
/// What stands for the database is a log of confirmed writes: numbered files, each synced before the
/// guest says so. **Not proven here:** that the managed database's engine opens on a restored disk. Its
/// recovery after a hard kill is `managed_db_loopback_roundtrip_survives_hibernate_and_reboot`'s.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn a_running_apps_disk_comes_back_on_an_empty_machine() {
    let Some(mut real) = boot("restore") else {
        return;
    };
    let (l, heard) = restored(&mut real);
    let id = real.s.id.clone();

    let on = Attached::to(&l.disk(&id));
    let mut vm = real.rt.block_on(start(&real.s, &on.0, "run-restored"));
    let log = vm.log_path().to_path_buf();
    wait_for(&log, 3);
    check_found(&log, heard);

    // No VM where this data directory's are: not the command's to stop.
    let inode = || l.disk(&id).metadata().unwrap().ino();
    let was = inode();
    let replace = ["--project", &id, "--newest", "--replace", "--yes"];
    let r = real.rt.block_on(l.run(&replace));
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.err.contains("the disk is in use (/dev/loop"), "{}", r.err);
    assert_eq!((inode(), l.kept(&id).len()), (was, 0));
    wait_for(&log, confirmed(&log) + 3);
    no_harm_done(&log);
    real.rt.block_on(vm.stop()).unwrap();
}

/// The disk of `real`, copied by the job while its VM runs, is put by the command onto an empty machine,
/// under `real`'s directory. Also how much was confirmed before the copy. The VM is stopped.
pub(super) fn restored(real: &mut Real) -> (New, usize) {
    write_record(real);
    let (id, dir) = (real.s.id.clone(), real.s.dir.clone());
    // The lab's disk isn't where a server keeps it, and that is where the job looks for one.
    let disks = vm_paths::data_disks(&dir, VmRole::App);
    std::fs::create_dir_all(&disks).unwrap();
    std::fs::hard_link(&real.s.img, disks.join(format!("{id}.img"))).unwrap();
    let (heard, o) = real.rt.block_on(async {
        let (platform, _) = adopted(&dir, &id).await;
        let copier = DiskCopier::of(&platform).await.unwrap();
        let devices: Arc<dyn Devices> = Arc::new(copier.clone());
        let r = rig().await;
        let (p, item) = r.project(&id, "tenant");
        let shared = Shared {
            limits: limits(),
            ..Shared::default()
        };
        // A busy host may cut a pause off, which is no copy and no harm.
        let mut tries = 0;
        let heard = loop {
            let (heard, turn) = (confirmed(&real.log), Turn::default());
            let done = r.worker.copy_disk(&devices, &shared, &p, item, &turn).await;
            cleared(&copier, &id).await;
            match done {
                Ok(Outcome::Copied) => break heard,
                other => eprintln!("[restore-disk] again: {other:?}"),
            }
            tries += 1;
            assert!(tries < 10, "never copied");
        };
        // It wrote on: the copy is of a moment, not of the end.
        wait_for(&real.log, confirmed(&real.log) + 3);
        let of = BTreeMap::from([(id.clone(), (p, item))]);
        (heard, Old { r, shared, of })
    });
    no_harm_done(&real.log);
    real.rt.block_on(real.vm.stop()).unwrap();

    let l = o.lose_to(tempfile::tempdir_in(&dir).unwrap());
    REAL_LOOPS.set(true);
    let out = real.rt.block_on(l.done(&["--all"]));
    assert!(out.contains(&format!("In place: {id}.")), "{out}");
    // Else restore-db would never pass over a database here.
    assert!(l.mark(&id).is_some(), "the mark doesn't hold");
    (l, heard)
}
