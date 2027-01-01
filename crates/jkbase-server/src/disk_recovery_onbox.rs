//! On-box: a server killed at every step of a copy, and the next one's first acts. The "server" is
//! this test binary run once more, which dies by SIGKILL at the step it is told; Firecracker is ours,
//! as it outlives a server. Run as `disk_moves/onbox.rs` says, with the filter `disk_recovery`.

use super::*;
use crate::disk_moves::onbox::prefix;
use crate::disk_moves::onbox::real_vm::{Real, boot, check, confirmed, sh, wait_for};
use crate::disk_moves::records::DiskRecords;
use crate::disk_moves::{On, Step, Vm, back, there};
use crate::disk_sweep::Sweeper;
use crate::handoff::HandoffRecord;
use crate::vm_identity::split_vm_id;
use crate::vm_lock::VmLocks;
use jkbase_control::store::Store;
use jkbase_orch::pause::Api;
use jkbase_orch::vm::{DataDrive, FcProcess, VmInstance};
use jkbase_substrate::disk_copy::{Cancel, Place, Prepared, has_open};
use jkbase_substrate::{FlockLease, Lease, LocalLoop};
use std::time::Instant;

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

pub(crate) fn disks(dir: &Path) -> LocalLoop {
    let place = Place {
        prefix: prefix(),
        ..Place::new(dir.join("areas"))
    };
    LocalLoop::open_with(dir, place).unwrap()
}

fn site(dir: &Path) -> Site {
    Site {
        copies: disks(dir).copies_of("app").unwrap().clone(),
        runtime_dir: dir.join("run"),
    }
}

/// A server over `dir`, which has the images and `run`.
pub(crate) fn server(dir: &Path) -> Arc<Mutex<PlatformState>> {
    let store = Store::open(&dir.join("control.redb")).unwrap();
    let mut plat = PlatformState::for_test(dir, store);
    plat.data_disk = Arc::new(disks(dir));
    Arc::new(Mutex::new(plat))
}

pub(crate) fn record(id: &str, pid: u32, starttime: u64, on: &Path) -> HandoffRecord {
    HandoffRecord {
        schema_version: handoff::SCHEMA_VERSION,
        project_id: id.to_string(),
        role: split_vm_id(id).1,
        fc_pid: pid,
        fc_starttime: starttime,
        ip: String::new(),
        tap: String::new(),
        mac: String::new(),
        loop_dev: Some(on.to_string_lossy().into_owned()),
        lease_epoch: None,
        base_rootfs_hash: String::new(),
        deployment_version: None,
    }
}

/// As adoption takes a survivor over, but for its agent, routes and project.
pub(crate) async fn adopt(platform: &Mutex<PlatformState>, id: &str) -> FcProcess {
    let mut plat = platform.lock().await;
    let run = plat.data_dir.join("run");
    let mut rec = handoff::read_strict(&run, id).unwrap();
    let on = loop_of(
        plat.data_disk.as_ref(),
        id,
        rec.fc_pid,
        rec.loop_dev.as_ref().unwrap(),
    );
    let host = plat.host_id.clone();
    let token = plat.lease.acquire(id, &host, DISK_LEASE_TTL).await.unwrap();
    let disks = plat.data_disk.clone();
    let adopted = disks.adopt_writer(id, &token, &on, rec.fc_pid, rec.fc_starttime);
    adopted.await.unwrap();
    let vm = VmInstance::adopt(id, &run, rec.fc_pid, rec.fc_starttime, None);
    let fc = vm.process().unwrap();
    plat.vms.insert(id.into(), vm);
    plat.disk_tokens.insert(id.into(), token);
    rec.loop_dev = Some(on);
    handoff::write(&run, id, &rec).unwrap();
    fc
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
    let disks: Arc<dyn DataDiskProvider> = Arc::new(disks(Path::new(&dir)));
    let lease = FlockLease::open(Path::new(&dir).join("leases"), "jkdm-old").unwrap();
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
    let api = Api {
        socket: site.runtime_dir.join(&id).join("firecracker.sock"),
        pid: Some(rec.fc_pid),
    };
    let drive = DataDrive::default();
    let (going, coming) = (
        |s: Step| die_at(&format!("there {s:?}")),
        |s: Step| die_at(&format!("back {s:?}")),
    );
    let vm = |at| Vm {
        api: &api,
        drive_id: "data",
        drive: &drive,
        records: &records,
        held: &crate::disk_moves::held::NotHeld,
        doubt: doubt(rec.fc_pid, rec.fc_starttime),
        budget: pause::BUDGET,
        is_jailed: false,
        at,
    };
    let img = site.copies.img(&id);
    let mut tries = 0;
    let d = loop {
        let prepared = Prepared::new(site.copies.place(), &id, &img, &Cancel::default()).unwrap();
        die_at("prepared");
        let d = prepared.build().unwrap();
        die_at("built");
        let m = there(&lock, &d, &from, &vm(&going));
        if m.on == On::New {
            break d;
        }
        // On a busy host the pause's push can outlast its budget.
        tries += 1;
        eprintln!("[disk-recovery] {point}: try {tries}: {m:?}");
        assert!(tries < 10);
        d.remove().unwrap();
    };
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
    let pid = crate::rootfs_cas::list_runtime_firecrackers(&site.runtime_dir)[0].0;
    let starttime = crate::adoption::proc_starttime(pid).unwrap();
    let rec = record(&s.id, pid, starttime, &on);
    handoff::write(&site.runtime_dir, &s.id, &rec).unwrap();
    for point in POINTS {
        let died = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "--nocapture",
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
        eprint!("{}", String::from_utf8_lossy(&died.stderr));
        let platform = server(&s.dir);
        let begun = Instant::now();
        rt.block_on(settle(&platform));
        let took = begun.elapsed();
        // It stops no VM and moves none.
        rt.block_on(async {
            adopt(&platform, &s.id).await;
            let site = Site::of(&platform, "app").await.unwrap();
            let copies = site.copies.clone();
            let mut sweeper = Sweeper::new(platform.clone(), site);
            assert!(
                swept(&mut sweeper, &platform, &s.id, Duration::from_secs(20)).await,
                "{point}: {:?} left",
                copies.left()
            );
        });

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
        assert_eq!(site.copies.left().unwrap(), Vec::<String>::new(), "{point}");
        drop(platform);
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

/// Look again and again, as the running server does, until nothing is left of `id` and no try has its
/// lock any more.
async fn swept(
    sweeper: &mut Sweeper,
    platform: &Mutex<PlatformState>,
    id: &str,
    wait: Duration,
) -> bool {
    let (copies, locks) = {
        let plat = platform.lock().await;
        let copies = plat.data_disk.copies_of("app").unwrap().clone();
        (copies, plat.vm_locks.clone())
    };
    let until = Instant::now() + wait;
    while Instant::now() < until {
        sweeper.round().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        if locks.try_lock(id).is_some()
            && !copies.left().unwrap().iter().any(|l| l == id)
            && !copies.with_devices().unwrap().iter().any(|l| l == id)
        {
            return true;
        }
    }
    false
}

/// The copier panics while the server runs on: with the VM on the live device, whether the devices are
/// registered or were dropped, the sweep brings it back without a restart. A write we saw fail bars
/// that, and then the device goes with the VM.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn an_abandoned_copy_is_swept_while_the_server_runs() {
    let Some(real) = boot("abandon") else { return };
    let Real {
        vm, s, on, log, rt, ..
    } = real;
    let site = site(&s.dir);
    let fc = vm.process().unwrap();
    let api = vm.api();
    let rec = record(&s.id, fc.pid, fc.starttime, &on);
    handoff::write(&site.runtime_dir, &s.id, &rec).unwrap();
    let platform = server(&s.dir);
    let (copies, records, locks) = rt.block_on(async {
        let mut plat = platform.lock().await;
        let host = plat.host_id.clone();
        let token = plat.lease.acquire(&s.id, &host, DISK_LEASE_TTL).await;
        let token = token.unwrap();
        let adopted =
            plat.data_disk
                .adopt_writer(&s.id, &token, on.to_str().unwrap(), fc.pid, fc.starttime);
        adopted.await.unwrap();
        plat.vms.insert(s.id.clone(), vm);
        plat.disk_tokens.insert(s.id.clone(), token.clone());
        let records = DiskRecords {
            disks: plat.data_disk.clone(),
            token,
            runtime_dir: site.runtime_dir.clone(),
            id: s.id.clone(),
            runtime: rt.handle().clone(),
        };
        let copies = plat.data_disk.copies_of("app").unwrap().clone();
        (copies, records, plat.vm_locks.clone())
    });
    let site = rt.block_on(Site::of(&platform, "app")).unwrap();
    let mut sweeper = Sweeper::new(platform.clone(), site.clone());
    let to_vm = Vm {
        api: &api,
        drive_id: "data",
        drive: &DataDrive::default(),
        records: &records,
        held: &crate::disk_moves::held::NotHeld,
        doubt: doubt(fc.pid, fc.starttime),
        budget: pause::BUDGET,
        is_jailed: false,
        at: &|_| {},
    };
    let mut from = on;
    let mark = PathBuf::from(format!(
        "/run/jkbase-disk-write-lost-{}-{}",
        fc.pid, fc.starttime
    ));
    for way in ["registered", "dropped", "write lost"] {
        let lock = locks.try_lock(&s.id).unwrap();
        if way == "dropped" {
            let img = copies.img(&s.id);
            let p = Prepared::new(copies.place(), &s.id, &img, &Cancel::default()).unwrap();
            let d = p.build().unwrap();
            let m = there(&lock, &d, &from, &to_vm);
            assert!(m.on == On::New, "{m:?}");
        } else {
            let copier = copies.prepare(&s.id).unwrap();
            let d = copies.build(&s.id).unwrap().upgrade().unwrap();
            let m = there(&lock, &d, &from, &to_vm);
            assert!(m.on == On::New, "{m:?}");
            drop(copier);
        }
        drop(lock);
        let heard = confirmed(&log);
        if way == "write lost" {
            std::fs::write(&mark, "").unwrap();
            assert!(!rt.block_on(swept(
                &mut sweeper,
                &platform,
                &s.id,
                Duration::from_secs(2)
            )));
            wait_for(&log, heard + 3);
            // Its next stop ends it.
            let mut vm = rt.block_on(async { platform.lock().await.vms.remove(&s.id).unwrap() });
            rt.block_on(vm.stop()).unwrap();
            std::fs::remove_file(&mark).unwrap();
        }
        let done = rt.block_on(swept(
            &mut sweeper,
            &platform,
            &s.id,
            Duration::from_secs(20),
        ));
        assert!(done, "{way}: left");
        if way != "write lost" {
            let named = handoff::read_strict(&site.runtime_dir, &s.id).unwrap();
            from = named.loop_dev.unwrap().into();
            assert!(has_open(fc.pid, &from).unwrap(), "{way}: {from:?}");
            wait_for(&log, heard + 3);
        }
    }
    check(&s.img, confirmed(&log));
    let log = String::from_utf8_lossy(&std::fs::read(&log).unwrap()).into_owned();
    for bad in ["GUEST stale", "GUEST error", "I/O error", "EXT4-fs error"] {
        assert!(!log.contains(bad), "{bad}");
    }
}

/// The VM of a dead server lets go of the live device only after many tries: other disks are swept
/// meanwhile, the VM's lock is free for a boot, and in the end nothing is left.
#[test]
#[ignore = "on-box: needs root, loops and dm"]
fn the_sweep_comes_back_until_a_slow_death_is_over() {
    let dir = PathBuf::from("/var/tmp").join(format!("{}sweep-{}", prefix(), std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ran = std::panic::catch_unwind(|| {
        let site = site(&dir);
        let id = |n: &str| format!("{}{n}-{}", prefix(), std::process::id());
        let mut dying = None;
        for n in ["slow", "quick"] {
            let img = site.copies.img(&id(n));
            std::fs::write(&img, vec![0u8; 1 << 20]).unwrap();
            let place = site.copies.place();
            let p = Prepared::new(place, &id(n), &img, &Cancel::default()).unwrap();
            let d = p.build().unwrap();
            let vm = std::fs::File::open(d.node()).unwrap();
            // Dropped with the live device in use, so it stays.
            drop(d);
            if n == "slow" {
                dying = Some(vm);
            }
        }
        rt.block_on(async {
            let platform = server(&dir);
            let of_server = Site::of(&platform, "app").await.unwrap();
            let mut sweeper = Sweeper::new(platform.clone(), of_server);
            let (slow, quick) = (id("slow"), id("quick"));
            assert!(!swept(&mut sweeper, &platform, &slow, Duration::from_secs(3)).await);
            assert!(swept(&mut sweeper, &platform, &quick, Duration::from_secs(1)).await);
            let locks = platform.lock().await.vm_locks.clone();
            let boot = locks.lock(&id("slow"), Duration::from_secs(1)).await;
            drop(boot.expect("a boot gets the lock"));
            drop(dying);
            assert!(swept(&mut sweeper, &platform, &slow, Duration::from_secs(10)).await);
        });
    });
    if ran.is_err() {
        let mine = format!("-{}", std::process::id());
        sh(&format!(
            "for d in $(dmsetup ls | cut -f1 | grep '^{}.*{mine}$'); do dmsetup remove --retry $d; done",
            prefix()
        ));
    }
    std::fs::remove_dir_all(&dir).unwrap();
    ran.unwrap();
}
