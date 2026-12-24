//! On-box: a server killed at every step of a copy, and the next one's first acts. The "server" is
//! this test binary run once more, which dies by SIGKILL at the step it is told; Firecracker is ours,
//! as it outlives a server. Run as `disk_moves/onbox.rs` says, with the filter `disk_recovery`.

use super::*;
use crate::disk_moves::onbox::real_vm::{Real, boot, check, confirmed, sh, wait_for};
use crate::disk_moves::records::DiskRecords;
use crate::disk_moves::{Step, there};
use crate::handoff::HandoffRecord;
use crate::vm_lock::VmLocks;
use jkbase_substrate::disk_copy::{Cancel, Prepared};
use jkbase_substrate::{DataDiskProvider, FlockLease, Lease, LocalLoop};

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

fn site(dir: &Path) -> Site {
    Site {
        place: Place {
            prefix: "jkdm-",
            ..Place::new(dir.join("areas"))
        },
        disks: dir.to_path_buf(),
        runtime_dir: dir.join("run"),
    }
}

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
    let site = site(Path::new(&dir));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let rec = handoff::read_strict(&site.runtime_dir, &id).unwrap();
    let from = PathBuf::from(rec.loop_dev.clone().unwrap());
    let disks: Arc<dyn DataDiskProvider> = Arc::new(LocalLoop::open(&site.disks).unwrap());
    let lease = FlockLease::open(site.disks.join("leases"), "jkdm-old").unwrap();
    let token = runtime.block_on(async {
        let token = lease
            .acquire(&id, "jkdm-old", DISK_LEASE_TTL)
            .await
            .unwrap();
        let loop_dev = from.to_str().unwrap();
        let adopted = disks.adopt_writer(&id, &token, loop_dev, rec.fc_pid, rec.fc_starttime);
        adopted.await.unwrap();
        token
    });
    let records = DiskRecords {
        disks,
        token,
        runtime_dir: site.runtime_dir.clone(),
        id: id.clone(),
        runtime: runtime.handle().clone(),
    };
    let lock = VmLocks::default().try_lock(&id).unwrap();
    let sock = site.runtime_dir.join(&id).join("firecracker.sock");
    let (going, coming) = (
        |s: Step| die_at(&format!("there {s:?}")),
        |s: Step| die_at(&format!("back {s:?}")),
    );
    let vm = |at| Vm {
        api: &sock,
        drive_id: "data",
        records: &records,
        doubt: doubt(&site.runtime_dir, &id, rec.fc_pid, rec.fc_starttime),
        budget: pause::BUDGET,
        at,
    };
    let prepared = Prepared::new(&site.place, &id, &site.img(&id), &Cancel::default()).unwrap();
    die_at("prepared");
    let d = prepared.build().unwrap();
    die_at("built");
    let m = there(&lock, &d, &from, &vm(&going));
    assert_eq!(m.on, On::New, "{m:?}");
    die_at("there");
    d.drop_frozen().unwrap();
    die_at("dropped");
    while back(&lock, &d, &vm(&coming)).on != On::New {}
    die_at("back");
    d.remove().unwrap();
    die_at("removed");
    panic!("still alive after {point}");
}

/// Wherever the server dies, the VM runs on without a restart, on the one loop its record names, with
/// all it confirmed, and nothing else is left.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn a_server_killed_at_any_step_leaves_a_vm_the_next_one_adopts() {
    let Some(real) = boot("kill") else { return };
    let Real {
        mut vm,
        s,
        on,
        log,
        rt,
    } = real;
    let site = site(&s.dir);
    let pid = rootfs_cas::list_runtime_firecrackers(&site.runtime_dir)[0].0;
    let starttime = crate::adoption::proc_starttime(pid).unwrap();
    let rec = HandoffRecord {
        schema_version: handoff::SCHEMA_VERSION,
        project_id: s.id.clone(),
        role: crate::vm_identity::VmRole::App,
        fc_pid: pid,
        fc_starttime: starttime,
        ip: String::new(),
        tap: String::new(),
        mac: String::new(),
        loop_dev: Some(on.to_string_lossy().into_owned()),
        lease_epoch: None,
        base_rootfs_hash: String::new(),
        deployment_version: None,
    };
    handoff::write(&site.runtime_dir, &s.id, &rec).unwrap();
    let lock = VmLocks::default().try_lock(&s.id).unwrap();
    for point in POINTS {
        let died = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "disk_recovery::onbox::a_server_that_dies",
            ])
            .env("JKDM_DIR", &s.dir)
            .env("JKDM_ID", &s.id)
            .env("JKDM_POINT", point)
            .output()
            .unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            died.status.signal(),
            Some(libc::SIGKILL),
            "{point}: {died:?}"
        );
        let begun = Instant::now();
        settle_vm(&lock, &site, pid, vm.socket_path()).unwrap_or_else(|e| panic!("{point}: {e:#}"));
        let took = begun.elapsed();
        sweep_disk(&lock, &site).unwrap();

        let rec = handoff::read_strict(&site.runtime_dir, &s.id).unwrap();
        let named = rec.loop_dev.unwrap();
        // The other loops unbind themselves, once udev has looked at them too.
        let until = Instant::now() + Duration::from_secs(10);
        let list = format!("losetup -n -O NAME -j {}", s.img.display());
        while sh(&list).trim() != named {
            assert!(
                Instant::now() < until,
                "{point}: {named}, but {}",
                sh(&list)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(has_open(pid, Path::new(&named)).unwrap(), "{point}");
        assert_eq!(site.place.left().unwrap(), Vec::<String>::new(), "{point}");
        // The next server's own check, as adoption makes it.
        rt.block_on(async {
            let lease = FlockLease::open(site.disks.join("leases"), "jkdm-new").unwrap();
            let token = lease
                .acquire(&s.id, "jkdm-new", DISK_LEASE_TTL)
                .await
                .unwrap();
            let disks = LocalLoop::open(&site.disks).unwrap();
            let adopted = disks
                .adopt_writer(&s.id, &token, &named, pid, starttime)
                .await;
            adopted.unwrap_or_else(|e| panic!("{point}: {e}"));
            lease.release(&token).await.unwrap();
        });
        wait_for(&log, confirmed(&log) + 3);
        eprintln!(
            "[disk-recovery] {point}: settled in {} ms",
            took.as_millis()
        );
    }
    rt.block_on(vm.stop()).unwrap();
    let heard = confirmed(&log);
    let until = Instant::now() + Duration::from_secs(10);
    while !sh(&format!("losetup -j {}", s.img.display()))
        .trim()
        .is_empty()
    {
        assert!(Instant::now() < until, "a loop is left");
        std::thread::sleep(Duration::from_millis(5));
    }
    check(&s.img, heard);
    let log = String::from_utf8_lossy(&std::fs::read(&log).unwrap()).into_owned();
    for bad in ["GUEST stale", "GUEST error", "I/O error", "EXT4-fs error"] {
        assert!(!log.contains(bad), "{bad}");
    }
}
