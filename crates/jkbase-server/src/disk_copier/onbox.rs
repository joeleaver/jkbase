//! On-box: the copier over real loops and devices, with a real Firecracker where the VM's part matters.
//! Run as `disk_moves/onbox.rs` says, with the filter `disk_copier`.

pub(crate) mod jailed;

use super::*;
use crate::data_disk::fence_data_disk;
use crate::disk_moves::onbox::prefix;
use crate::disk_moves::onbox::real_vm::{Real, boot, check, confirmed, sh, wait_for};
use crate::disk_recovery::onbox::{adopt, record, server};
use crate::disk_recovery::settle;
use crate::handoff;
use crate::hibernate::{Why, hibernate_project};
use crate::log_shipper::LogShipper;
use crate::platform::VmLifecycle;
use crate::teardown::free_vm;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::VmAllocation;
use jkbase_orch::vm::FcProcess;
use jkbase_substrate::disk_copy::has_open;
use std::os::unix::fs::FileExt;
use std::path::Path;

const MB: usize = 1 << 20;
/// Longer than any try of the sweep's.
const SOON: Duration = Duration::from_secs(30);

/// All that the frozen device shows, read as the job does: with aligned buffers.
fn read(view: &File, len: usize) -> Vec<u8> {
    const ALIGN: usize = 4096;
    let mut buf = vec![0u8; MB + ALIGN];
    let at = buf.as_ptr().align_offset(ALIGN);
    let mut all = Vec::with_capacity(len);
    while all.len() < len {
        let n = MB.min(len - all.len());
        let chunk = &mut buf[at..at + n];
        view.read_exact_at(chunk, all.len() as u64).unwrap();
        all.extend_from_slice(chunk);
    }
    all
}

/// Wait until nothing is left of `id`'s copy.
pub(crate) async fn cleared(c: &DiskCopier, id: &str) {
    let until = Instant::now() + SOON;
    while !c.copies(id).is_clear(id).unwrap() {
        assert!(Instant::now() < until, "something is left of the copy");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(c.occupied().await.unwrap(), None);
}

/// A server that has adopted the VM, which `real` is.
pub(crate) async fn adopted(dir: &Path, id: &str) -> (Arc<Mutex<PlatformState>>, FcProcess) {
    let platform = server(dir);
    settle(&platform).await;
    let fc = adopt(&platform, id).await;
    let mut plat = platform.lock().await;
    plat.vm_states.insert(id.into(), VmLifecycle::Running);
    plat.vm_incarnations.commit(id);
    drop(plat);
    (platform, fc)
}

pub(crate) fn write_record(real: &Real) {
    let fc = real.vm.process().unwrap();
    let rec = record(&real.s.id, fc.pid, fc.starttime, &real.on);
    handoff::write(&real.s.dir.join("run"), &real.s.id, &rec).unwrap();
}

/// Freeze a running app's disk: a busy host may cut a pause off, which is no copy and no harm.
async fn frozen(c: &DiskCopier, id: &str) -> Frozen {
    for _ in 0..10 {
        match c.freeze(id).await {
            Ok(frozen) => return frozen,
            Err(e) => eprintln!("[disk-copier] again: {e:?}"),
        }
        cleared(c, id).await;
    }
    panic!("never frozen");
}

pub(crate) fn no_harm_done(log: &Path) {
    let harm = harm(log);
    assert!(harm.is_empty(), "{harm:#?}");
}

/// The guest's lines that tell of an error.
fn harm(log: &Path) -> Vec<String> {
    const BAD: [&str; 4] = ["GUEST stale", "GUEST error", "I/O error", "EXT4-fs error"];
    let log = String::from_utf8_lossy(&std::fs::read(log).unwrap()).into_owned();
    let bad = log.lines().filter(|l| BAD.iter().any(|b| l.contains(b)));
    bad.map(String::from).collect()
}

/// Decides whether disks may be offered at all: the copy of an app that never stops writing is its disk
/// at the pause, and afterwards, ended or dropped, the app runs on a plain loop.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn a_running_apps_copy_is_its_disk_at_the_pause() {
    let Some(real) = boot("copier") else { return };
    write_record(&real);
    let (id, img) = (real.s.id.clone(), real.s.img.clone());
    let len = std::fs::metadata(&img).unwrap().len() as usize;
    real.rt.block_on(async {
        let (platform, fc) = adopted(&real.s.dir, &id).await;
        let c = DiskCopier::of(&platform).await.unwrap();
        for way in ["ended", "dropped"] {
            let heard = confirmed(&real.log);
            let f = frozen(&c, &id).await;
            assert!(f.asleep.is_none() && c.occupied().await.unwrap().is_some());
            let copy = read(&f.view, len);
            wait_for(&real.log, confirmed(&real.log) + 5);
            assert!(read(&f.view, len) == copy, "{way}: it moved");
            let Frozen {
                image, view, hold, ..
            } = f;
            drop((image, view));
            hold.still_exact().await.unwrap();
            match way {
                "ended" => hold.end().await.unwrap(),
                _ => drop(hold),
            }
            cleared(&c, &id).await;
            let on = loop_open_by(fc.pid, &img).unwrap().expect("on a loop");
            let rec = handoff::read_strict(&real.s.dir.join("run"), &id).unwrap();
            assert_eq!(rec.loop_dev.as_deref(), on.to_str());
            let file = real.s.dir.join("copy.img");
            std::fs::write(&file, copy).unwrap();
            check(&file, heard);
            wait_for(&real.log, confirmed(&real.log) + 3);
        }
    });
    no_harm_done(&real.log);
}

/// Decides whether an app may sleep while it is copied, or its copy has to end first: the copy reads on
/// and is exact, and the disk's lease is free when it is over.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn an_app_put_to_sleep_during_its_copy() {
    let Some(real) = boot("copier-sleep") else {
        return;
    };
    write_record(&real);
    let (id, dir) = (real.s.id.clone(), real.s.dir.clone());
    let len = std::fs::metadata(&real.s.img).unwrap().len() as usize;
    real.rt.block_on(async {
        let (platform, fc) = adopted(&dir, &id).await;
        // The guest has no network: an agent that says yes to everything.
        let agent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ip = agent.local_addr().unwrap().to_string();
        let app = axum::Router::new().fallback(async || "");
        tokio::spawn(async move { axum::serve(agent, app).await });
        let alloc = VmAllocation {
            project_id: id.clone(),
            ip,
            tap_device: "none".into(),
            mac: "02:00:00:00:00:01".into(),
            host_id: "test-host".into(),
            placement_epoch: 0,
            held_since: None,
        };
        let (store, locks, lease) = {
            let plat = platform.lock().await;
            (
                plat.store.clone(),
                plat.vm_locks.clone(),
                plat.lease.clone(),
            )
        };
        store.save_vm_allocation(&alloc).unwrap();
        let c = DiskCopier::of(&platform).await.unwrap();
        let heard = confirmed(&real.log);
        let f = frozen(&c, &id).await;
        let copy = read(&f.view, len);

        let logs = dir.join("logs");
        let shipper = LogShipper::new(LogStore::new(logs.clone()), logs.join("cursors"));
        let lock = locks.try_lock(&id).unwrap();
        // An adopted Firecracker is init's child; this one is the test's, and stays a zombie unless reaped.
        let pid = fc.pid as libc::pid_t;
        // SAFETY: a wait for a child of ours, with nowhere to write its status to.
        let reaper =
            std::thread::spawn(move || unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) });
        hibernate_project(
            &lock,
            &platform,
            &Default::default(),
            &shipper,
            Why::MustStop,
        )
        .await;
        drop(lock);
        assert!(!Path::new(&format!("/proc/{}/fd/0", fc.pid)).exists());
        assert_eq!(reaper.join().unwrap(), pid);
        assert!(read(&f.view, len) == copy, "it moved");
        drop((f.image, f.view));
        f.hold.still_exact().await.unwrap();
        f.hold.end().await.unwrap();
        cleared(&c, &id).await;
        let file = dir.join("copy.img");
        std::fs::write(&file, copy).unwrap();
        check(&file, heard);
        let token = lease.acquire(&id, "test-host", DISK_LEASE_TTL).await;
        lease.release(&token.unwrap()).await.unwrap();
    });
    no_harm_done(&real.log);
}

/// Decides whether sleeping apps are copied at all, or only running ones: one that boots meanwhile
/// neither waits nor shows in the copy, and one deleted meanwhile takes the copy along.
#[test]
#[ignore = "on-box: needs root, loops and device-mapper"]
fn a_sleeping_app_is_copied_restarted_and_deleted() {
    let id = format!("{}asleep-{}", prefix(), std::process::id());
    let dir = PathBuf::from("/var/tmp").join(&id);
    std::fs::create_dir(&dir).unwrap();
    let img = dir.join(format!("{id}.img"));
    std::fs::write(&img, vec![1u8; 8 * MB]).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ran = catch_unwind(AssertUnwindSafe(|| {
        rt.block_on(async {
            let platform = server(&dir);
            let c = DiskCopier::of(&platform).await.unwrap();
            let (disks, lease, locks, launcher) = {
                let plat = platform.lock().await;
                (
                    plat.data_disk.clone(),
                    plat.lease.clone(),
                    plat.vm_locks.clone(),
                    crate::vm_launch::Launcher::of(&plat),
                )
            };
            // Nobody comes: as it was, and known to be.
            let f = c.freeze(&id).await.unwrap();
            let stamp = f.asleep.unwrap();
            assert!(read(&f.view, 8 * MB) == vec![1u8; 8 * MB]);
            drop((f.image, f.view));
            f.hold.still_exact().await.unwrap();
            f.hold.end().await.unwrap();
            cleared(&c, &id).await;
            assert!(c.unchanged(&id, stamp).await.unwrap());

            // It boots, writes, and is stopped, all while it is read.
            let f = c.freeze(&id).await.unwrap();
            let lock = locks.lock(&id, SOON).await.unwrap();
            let begun = Instant::now();
            let boots = fence_data_disk(&disks, &lease, "test-host", &id, 8, &launcher);
            let guard = boots.await.unwrap();
            assert!(begun.elapsed() < Duration::from_secs(1), "it waited");
            let vm = File::options().write(true).open(guard.device()).unwrap();
            vm.write_all_at(&vec![2u8; MB], 0).unwrap();
            vm.sync_all().unwrap();
            drop(lock);
            assert!(read(&f.view, 8 * MB) == vec![1u8; 8 * MB], "it moved");
            drop(vm);
            let lock = locks.lock(&id, SOON).await.unwrap();
            guard.release().await;
            drop(lock);
            drop((f.image, f.view));
            f.hold.still_exact().await.unwrap();
            f.hold.end().await.unwrap();
            cleared(&c, &id).await;
            assert!(!c.unchanged(&id, stamp).await.unwrap());
            assert!(std::fs::read(&img).unwrap()[..MB] == vec![2u8; MB], "lost");

            // It is deleted.
            let f = c.freeze(&id).await.unwrap();
            let lock = locks.lock(&id, SOON).await.unwrap();
            assert_eq!(
                free_vm(&lock, &platform, vec![]).await,
                Vec::<String>::new()
            );
            drop(lock);
            assert!(!img.exists());
            assert!(f.hold.still_exact().await.is_err());
            drop((f.image, f.view));
            f.hold.end().await.unwrap();
            cleared(&c, &id).await;
            assert!(matches!(c.freeze(&id).await, Err(NotFrozen::NoDisk)));
        });
    }));
    // By name, whatever became of the test.
    sh(&format!(
        "for d in $(dmsetup ls | cut -f1 | grep '^{}.*:{id}$'); do dmsetup remove --retry $d; done",
        prefix()
    ));
    std::fs::remove_dir_all(&dir).unwrap();
    ran.unwrap();
}

/// The server that dies while it reads. Not a test of its own.
#[test]
#[ignore = "run by the other test here"]
fn a_server_that_dies_reading() {
    let var = |k: &str| std::env::var(k).ok();
    let (Some(dir), Some(id)) = (var("JKDM_DIR"), var("JKDM_ID")) else {
        return;
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (platform, _) = adopted(Path::new(&dir), &id).await;
        let c = DiskCopier::of(&platform).await.unwrap();
        let f = frozen(&c, &id).await;
        read(&f.view, MB);
        // SAFETY: no pointers; it ends this process.
        unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    });
}

/// Decides whether a start has anything to clean up beyond what the sweep does: the app runs on without
/// a restart, and the next server copies it again.
#[test]
#[ignore = "on-box: needs KVM + root + a static busybox"]
fn a_server_killed_during_a_copy_and_the_next() {
    let Some(real) = boot("copier-kill") else {
        return;
    };
    write_record(&real);
    let died = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "--nocapture"])
        .arg("disk_copier::onbox::a_server_that_dies_reading")
        .env("JKDM_DIR", &real.s.dir)
        .env("JKDM_ID", &real.s.id)
        .output()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(died.status.signal(), Some(libc::SIGKILL), "{died:?}");
    let id = real.s.id.clone();
    real.rt.block_on(async {
        let (platform, fc) = adopted(&real.s.dir, &id).await;
        let c = DiskCopier::of(&platform).await.unwrap();
        assert_eq!(c.occupied().await.unwrap(), Some(id.clone()));
        assert!(matches!(c.freeze(&id).await, Err(NotFrozen::Failed(_))));
        let sweeps = tokio::spawn(crate::disk_sweep::run(platform.clone()));
        cleared(&c, &id).await;
        let heard = confirmed(&real.log);
        wait_for(&real.log, heard + 3);
        let f = frozen(&c, &id).await;
        drop((f.image, f.view));
        f.hold.end().await.unwrap();
        cleared(&c, &id).await;
        let on = loop_open_by(fc.pid, &real.s.img).unwrap().unwrap();
        assert!(has_open(fc.pid, &on).unwrap());
        sweeps.abort();
    });
    no_harm_done(&real.log);
}
