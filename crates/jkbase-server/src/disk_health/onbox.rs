//! The whole check against one real microVM, its image on a device that the test makes slow or stops.

use super::check::{Before, Outcome, World, check};
use super::judge::{OWN_WRITES, OwnDisk, Verdict};
use super::moved::Refused;
use super::own_disk::HostDisk;
use super::report;
use super::steps::{self, Step, Went};
use super::vms::Vms;
use crate::build_orchestrator::onbox::disk_check::{GUEST, TAP, app, app_does, boot, up};
use crate::disk_copier::DiskCopier;
use crate::disk_copier::onbox::jailed::slow::Slow;
use crate::offsite::disk_copy::{Devices, NotFrozen};
use crate::platform::{PlatformState, RUNTIME_CGROUP_PARENT, VmLifecycle};
use jkbase_control::store::{Store, VmAllocation};
use jkbase_substrate::disk_copy::loop_open_by;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const ID: &str = "jkdisk";
/// A commit of the guest's file system and the host's own writeback, with time to spare.
const WRITTEN_BACK: Duration = Duration::from_secs(45);
const HANGS_FOR: Duration = Duration::from_secs(180);

/// Writes until told to stop, more than the host lets anybody leave unwritten.
const WRITER: &str = "rm -f /data/stop; (while ! test -e /data/stop; do dd if=/dev/zero of=/data/f bs=1M count=64 conv=fsync; done) </dev/null >/dev/null 2>&1 &";

/// The VM's loop takes little that is unwritten, as the disk below it does (`Slow::mount`): its writers
/// would else go on in the host's memory, of which the whole image is a small part. Until it is dropped,
/// as the loop is the next one's too.
struct TakesLittle(PathBuf);

impl TakesLittle {
    fn of(disk: &Path) -> Self {
        let bdi = Path::new("/sys/block").join(disk.file_name().unwrap());
        let takes = Self(bdi.join("bdi"));
        std::fs::write(takes.0.join("strict_limit"), "1").unwrap();
        std::fs::write(takes.0.join("max_bytes"), (16 << 20).to_string()).unwrap();
        takes
    }
}

impl Drop for TakesLittle {
    fn drop(&mut self) {
        for (what, usual) in [("strict_limit", "0"), ("max_ratio", "100")] {
            if let Err(e) = std::fs::write(self.0.join(what), usual) {
                eprintln!("{what} of {}: {e}", self.0.display());
            }
        }
    }
}

/// Decides whether the steps that a verdict may lead to can be built on it, or the rules need another
/// signal first: a host's disk that stops gives "host", a slow one never "guest", a guest that hangs on a
/// host with nothing to do "guest"; the check's own write stays within what is allowed for it. And that
/// a frozen disk gets the steps and no restart.
///
/// Last, that a copy goes by it: one of a well guest counts, and one that hangs comes back and isn't moved
/// again.
///
///   As `the_agent_tells_of_its_disk`, with dmsetup and losetup; as root:
///   tools/onbox-ns.sh <test-bin> --ignored --nocapture a_real_disk_that_hangs_is_told_from_a_slow_one
#[tokio::test(flavor = "multi_thread")]
#[ignore = "on-box: needs KVM + root + a static busybox + the musl agent + dmsetup + a netns"]
async fn a_real_disk_that_hangs_is_told_from_a_slow_one() {
    let dir = tempfile::Builder::new()
        .prefix("jkdisk-")
        .tempdir()
        .unwrap();
    let on = dir.path().join("jkdh");
    std::fs::create_dir(&on).unwrap();
    // Dropped last: resumed and quick again, whatever fails.
    let slow = Slow::mount(&on);
    let has_parent = Path::new(RUNTIME_CGROUP_PARENT).exists();

    let store = Store::open(&dir.path().join("db.redb")).unwrap();
    store
        .create_project(&crate::vm_test_host::project(ID))
        .unwrap();
    let slot = VmAllocation {
        project_id: ID.into(),
        ip: GUEST.into(),
        tap_device: TAP.into(),
        mac: String::new(),
        host_id: "test-host".into(),
        placement_epoch: 0,
        held_since: None,
    };
    store.save_vm_allocation(&slot).unwrap();
    let mut plat = PlatformState::for_test(&on, store);
    let lease = crate::ha_lease::DISK_LEASE_TTL;
    let token = plat.lease.acquire(ID, "test-host", lease).await.unwrap();
    plat.data_disk.ensure(ID, 256 << 20).await.unwrap();
    let disk = plat.data_disk.attach_rwo(ID, &token).await.unwrap();
    let vm = boot(
        dir.path(),
        ID,
        disk.path.clone(),
        Some(PathBuf::from(RUNTIME_CGROUP_PARENT)),
    )
    .await;
    let pid = vm.pid();
    plat.disk_tokens.insert(ID.into(), token);
    plat.vms.insert(ID.into(), vm);
    plat.vm_states.insert(ID.into(), VmLifecycle::Running);
    plat.vm_incarnations.commit(ID);
    let incarnation = plat.vm_incarnations.current(ID).unwrap();
    let platform = Arc::new(Mutex::new(plat));

    let slow = Arc::new(StdMutex::new(slow));
    // Its own task, so that the VM is stopped whatever fails.
    let looked = look(
        platform.clone(),
        slow.clone(),
        dir.path().into(),
        on,
        disk.path,
    );
    let looked = tokio::spawn(looked).await;
    {
        let slow = slow.lock().unwrap_or_else(|e| e.into_inner());
        slow.goes_on();
        slow.delay(0);
    }
    let mut plat = platform.lock().await;
    let same = plat.vm_incarnations.current(ID) == Some(incarnation)
        && plat.vm_states.get(ID) == Some(&VmLifecycle::Running)
        && plat.vms[ID].pid() == pid;
    plat.vms.get_mut(ID).unwrap().stop().await.unwrap();
    plat.data_disk.detach(ID).await.unwrap();
    if !has_parent {
        let _ = std::fs::remove_dir(RUNTIME_CGROUP_PARENT);
    }
    looked.unwrap();
    assert!(
        same,
        "something but the steps and a copy was done to the VM"
    );
}

async fn asked(vms: &Vms, when: &str) -> Outcome {
    let o = check(vms, ID, &Before::default()).await;
    println!("[check] {when}: {:?} after {:?}", o.verdict, o.took);
    for l in o.looks.iter().filter(|l| l.signals.is_some()) {
        println!("[check]   {:?} {:?}", l.answer, l.signals);
    }
    o
}

async fn is_well_again(vms: &Vms, after: &str) {
    let until = Instant::now() + Duration::from_secs(120);
    while asked(vms, after).await.verdict != Verdict::Well {
        assert!(Instant::now() < until, "not well after {after}");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn look(
    platform: Arc<Mutex<PlatformState>>,
    slow: Arc<StdMutex<Slow>>,
    sound: PathBuf,
    on: PathBuf,
    disk: PathBuf,
) {
    up().await;
    // Its own writes go to a disk that is well, so that only the VM's own signals tell.
    let by_signals = Arc::new(Vms::new(platform.clone(), HostDisk::new(&sound)));
    // As the server's: in the data directory, on the same disk as the images.
    let as_served = Vms::new(platform.clone(), HostDisk::new(&on));
    let vms = &*by_signals;

    // An idle guest, and what the question alone costs its device.
    app_does("sync").await;
    tokio::time::sleep(WRITTEN_BACK).await;
    let vm = vms.vm(ID).await.unwrap();
    let before = vms.device(&vm).await.expect("the VM's device");
    assert_eq!(asked(vms, "idle").await.verdict, Verdict::Well);
    tokio::time::sleep(WRITTEN_BACK).await;
    let after = vms.device(&vm).await.unwrap();
    let cost = after.completed - before.completed;
    println!("[check] one question cost {cost} requests: {before:?} {after:?}");
    assert!((1..=OWN_WRITES).contains(&cost), "{cost}");

    // The guest hangs, the host has nothing to do.
    app_does("fsfreeze --freeze /data").await;
    let o = asked(vms, "frozen").await;
    assert_eq!(o.verdict, Verdict::Guest);
    assert!(o.is_quiet);
    let incarnation = platform.lock().await.vm_incarnations.current(ID).unwrap();
    // Frozen, it isn't healed by a pause and resume, and there is no second step for it.
    let went = steps_after(&by_signals, incarnation, o).await;
    assert_eq!(went.steps, [Step::PauseAndResume]);
    let again = by_signals.no_steps(ID, incarnation).await;
    assert_eq!(again, Some("this hang had its steps"));
    app_does("fsfreeze --unfreeze /data").await;
    is_well_again(vms, "the thaw").await;
    vms.hang_is_over(ID).await;

    // Slow, under a steady writer.
    let _little = TakesLittle::of(&disk);
    app_does(WRITER).await;
    for ms in [50, 500, 3000] {
        slow.lock().unwrap().delay(ms);
        for _ in 0..2 {
            let o = asked(vms, &format!("{ms} ms a request")).await;
            assert_ne!(o.verdict, Verdict::Guest, "{ms} ms");
        }
        slow.lock().unwrap().delay(0);
        is_well_again(vms, "the slow disk").await;
    }

    // The host's disk stops under the same writer.
    slow.lock().unwrap().hangs();
    // Until the host's cache takes no more: up to then its device still completes what the guest writes.
    tokio::time::sleep(Duration::from_secs(15)).await;
    let until = Instant::now() + HANGS_FOR;
    while Instant::now() < until {
        let (a, b) = tokio::join!(
            asked(vms, "stopped, by its signals"),
            asked(&as_served, "stopped, as served")
        );
        assert_eq!(a.verdict, Verdict::Host { own: false });
        assert_eq!(b.verdict, Verdict::Host { own: true });
        assert!(matches!(
            as_served.own_disk(tokio::time::Instant::now()),
            OwnDisk::Waits(_)
        ));
    }
    slow.lock().unwrap().goes_on();
    is_well_again(vms, "the host's hang").await;
    is_well_again(&as_served, "the host's hang").await;
    app_does("touch /data/stop").await;
    is_well_again(vms, "the writer").await;
    copied(&platform, &by_signals).await;
    println!("{}", app("ls -l /data").await);
}

/// The steps after `o`, a "guest", none of which heals a frozen disk.
async fn steps_after(vms: &Arc<Vms>, incarnation: u64, o: Outcome) -> Went {
    let path = report::write(vms.clone(), ID.into(), incarnation, o.clone()).await;
    let path = path.expect("a report");
    let hands = vms.clone().hands(ID, path.clone());
    let went = steps::run(&hands, ID, incarnation, &o).await;
    println!("[check] steps: {:?}", went.steps);
    assert_eq!(went.healed_by, None);
    assert_eq!(went.last.as_ref().unwrap().verdict, Verdict::Guest);
    let report = std::fs::read_to_string(path).unwrap();
    println!("{report}");
    assert!(report.contains("no step helped"));
    went
}

/// A copy of a well guest counts. One that hangs while it is on the copy's device is brought back by the
/// second step, which ends the copy, and isn't moved again.
async fn copied(platform: &Arc<Mutex<PlatformState>>, vms: &Arc<Vms>) {
    let c = DiskCopier::of(platform).await.unwrap();
    let (fc, img) = {
        let plat = platform.lock().await;
        let disks = plat.data_disk.copies_of(ID).unwrap();
        (plat.vms[ID].process().unwrap(), disks.img(ID))
    };
    let incarnation = platform.lock().await.vm_incarnations.current(ID).unwrap();
    let is_on_a_loop = || loop_open_by(fc.pid, &img).unwrap().is_some();
    for hangs in [false, true] {
        let f = c.freeze(ID).await.unwrap();
        assert!(!is_on_a_loop());
        f.hold.guest_was_well().await.unwrap();
        if hangs {
            app_does("fsfreeze --freeze /data").await;
            let o = asked(vms, "frozen on the copy's device").await;
            assert_eq!(o.verdict, Verdict::Guest);
            // Its reader is still at it.
            let went = steps_after(vms, incarnation, o).await;
            assert_eq!(went.steps, [Step::PauseAndResume, Step::OffTheCopy]);
            assert!(is_on_a_loop());
            assert!(f.hold.still_exact().await.is_err(), "its copy counts");
        }
        drop((f.image, f.view));
        f.hold.end().await.unwrap();
        assert!(is_on_a_loop(), "it stays in between");
    }
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        assert!(Instant::now() < until, "nobody saw it hang");
        tokio::time::sleep(Duration::from_secs(2)).await;
        let checks = platform.lock().await.disk_checks.clone();
        if checks.moves.may_move(&fc).is_err() {
            break;
        }
    }
    app_does("fsfreeze --unfreeze /data").await;
    is_well_again(vms, "the thaw after a copy").await;
    let Err(NotFrozen::Refused(Refused::Hung)) = c.freeze(ID).await else {
        panic!("moved again, or a failure");
    };
    assert!(is_on_a_loop());
}
