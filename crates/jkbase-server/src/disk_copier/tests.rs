//! What needs no root: no loop is bound here and no device made, so a freeze can only fail.

use super::*;
use crate::data_disk::DisksByRole;
use crate::disk_health::moved::tests::counted;
use crate::disk_health::mover::Look;
use crate::offsite::disk_answers::{NoAnswer, Refused};
use crate::offsite::disk_copy::Hold;
use crate::vm_test_host::Host;
use jkbase_orch::vm::{JailConfig, VmInstance};
use jkbase_substrate::FlockLease;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

const ID: &str = "vmops-a";
const SOON: Duration = Duration::from_secs(10);

async fn copier(h: &Host) -> DiskCopier {
    DiskCopier::of(&h.planes.platform).await.unwrap()
}

/// `ID` sleeps, with this on its disk.
fn asleep(h: &Host, disk: &[u8]) -> Stamp {
    std::fs::write(h.image(ID), disk).unwrap();
    Stamp::of(&std::fs::metadata(h.image(ID)).unwrap())
}

#[tokio::test]
async fn a_disk_is_told_by_its_image_alone() {
    let h = Host::new();
    let c = copier(&h).await;
    assert_eq!(c.disk(ID).await.unwrap(), None);
    asleep(&h, &[1; 1 << 20]);
    let disk = c.disk(ID).await.unwrap().unwrap();
    let billed = app_disk_bytes(h.dir.path(), ID).unwrap().unwrap();
    assert_eq!(disk.allocated, billed);
    // The disk and 2%, in whole chunks.
    assert_eq!(disk.area_bytes, (17 << 16));
    assert_eq!(disk.areas, c.copies(ID).place().areas);
}

/// Every reason to copy a disk whole again, and the one not to.
#[tokio::test]
async fn unchanged_is_a_disk_nobody_has_or_had() {
    let h = Host::new();
    let c = copier(&h).await;
    let stamp = asleep(&h, b"disk");
    assert!(c.unchanged(ID, stamp).await.unwrap());

    let lock = h.plat().await.vm_locks.try_lock(ID).unwrap();
    assert!(!c.unchanged(ID, stamp).await.unwrap(), "somebody has it");
    drop(lock);

    let vm = h.run_vm(ID).await;
    let now = Stamp::of(&std::fs::metadata(h.image(ID)).unwrap());
    assert!(!c.unchanged(ID, now).await.unwrap(), "it runs");
    // Any one of the three is enough.
    let token = h.plat().await.disk_tokens.remove(ID).unwrap();
    assert!(!c.unchanged(ID, now).await.unwrap(), "it runs still");
    let fc = h.plat().await.vms.remove(ID).unwrap().process().unwrap();
    h.plat().await.disk_tokens.insert(ID.into(), token);
    assert!(!c.unchanged(ID, now).await.unwrap(), "its end isn't proven");
    h.plat().await.disk_tokens.remove(ID);
    h.plat().await.fc_stopping.insert(ID.into(), fc);
    assert!(!c.unchanged(ID, now).await.unwrap(), "it is being stopped");
    h.plat().await.fc_stopping.remove(ID);
    drop(vm);
    assert!(c.unchanged(ID, now).await.unwrap());

    std::thread::sleep(Duration::from_millis(20));
    let later = asleep(&h, b"Disk");
    assert!(!c.unchanged(ID, now).await.unwrap(), "written to");
    std::fs::remove_file(h.image(ID)).unwrap();
    assert!(!c.unchanged(ID, later).await.unwrap(), "deleted");
}

/// Any snapshot's area is, a disk's empty directory isn't.
#[tokio::test]
async fn only_an_area_is_in_the_way() {
    let h = Host::new();
    let c = copier(&h).await;
    assert_eq!(c.occupied().await.unwrap(), None);
    let area = c.copies(ID).place().area("another");
    std::fs::create_dir_all(area.parent().unwrap()).unwrap();
    assert_eq!(c.occupied().await.unwrap(), None);
    std::fs::write(&area, "").unwrap();
    assert_eq!(c.occupied().await.unwrap().as_deref(), Some("another"));
}

/// A host whose mail disks are apart, as a server's are.
async fn by_role() -> Host {
    let h = Host::new();
    let disks = DisksByRole::open(h.dir.path()).unwrap();
    h.plat().await.data_disk = Arc::new(disks);
    h
}

/// Tenants' disks and mail disks take turns: the room for one snapshot is what the host keeps free.
#[tokio::test]
async fn an_area_on_either_side_is_in_the_way() {
    for id in [ID, "vmops-a.mail"] {
        let h = by_role().await;
        let c = copier(&h).await;
        assert_eq!(c.occupied().await.unwrap(), None);
        let area = c.copies(id).place().area(id);
        std::fs::create_dir_all(area.parent().unwrap()).unwrap();
        std::fs::write(&area, "").unwrap();
        assert_eq!(c.occupied().await.unwrap().as_deref(), Some(id));
    }
}

/// A mail disk is measured where it is, and one that is gone is no failure. The copies themselves:
/// `onbox/jailed`.
#[tokio::test]
async fn a_mail_disk_is_found_in_its_own_place() {
    let h = by_role().await;
    let c = copier(&h).await;
    let id = "vmops-a.mail";
    asleep(&h, &[1; 1 << 20]);
    assert_eq!(c.disk(id).await.unwrap(), None);
    std::fs::write(c.copies(id).img(id), [1; 4096]).unwrap();
    let disk = c.disk(id).await.unwrap().unwrap();
    assert_eq!(disk.areas, h.dir.path().join("mail/disk-areas"));
    std::fs::remove_file(c.copies(id).img(id)).unwrap();
    assert!(matches!(c.freeze(id).await, Err(NotFrozen::NoDisk)));
}

/// A server that goes has no copy begin on either side.
#[tokio::test]
async fn the_end_of_the_copies_is_that_of_both_sides() {
    let h = by_role().await;
    let plat = &h.planes.platform;
    let sites = Site::all(plat).await;
    let runs: Vec<_> = sites.iter().map(|s| s.runtime_dir.clone()).collect();
    let data = h.dir.path();
    assert_eq!(runs, [data.join("run"), data.join("mail/run")]);
    for (id, site) in [(ID, &sites[0]), ("vmops-a.mail", &sites[1])] {
        let of = Site::of(plat, id).await.unwrap();
        assert_eq!(of.runtime_dir, site.runtime_dir);
        assert_eq!(of.copies.place().areas, site.copies.place().areas);
    }
    crate::disk_leave::end_copies(plat).await;
    assert!(sites.iter().all(|s| s.copies.is_closed()));
}

#[tokio::test]
async fn an_apps_own_memory_snapshot_goes_before_others() {
    let h = Host::new();
    let c = copier(&h).await;
    let writing = h.plat().await.sleeps.writing.clone();
    assert_eq!(c.memory_snapshot(ID), None);
    let other = writing.begin("vmops-b");
    assert_eq!(c.memory_snapshot(ID), Some(Whose::Others));
    let own = writing.begin(ID);
    assert_eq!(c.memory_snapshot(ID), Some(Whose::Own));
    drop((other, own));
    assert_eq!(c.memory_snapshot(ID), None);
}

/// Four bytes are no disk, so its freeze fails with or without the rights to make devices.
#[tokio::test]
async fn a_freeze_that_cant_be_says_why_and_leaves_nothing() {
    let h = Host::new();
    let c = copier(&h).await;
    assert!(matches!(c.freeze(ID).await, Err(NotFrozen::NoDisk)));
    asleep(&h, b"disk");
    assert!(matches!(c.freeze(ID).await, Err(NotFrozen::Failed(_))));
    assert!(!c.copies(ID).place().areas.join(ID).exists());
    assert!(h.plat().await.vm_locks.try_lock(ID).is_some());
    c.copies(ID).close();
    assert!(matches!(c.freeze(ID).await, Err(NotFrozen::Stopping)));
}

#[test]
fn only_a_held_loop_is_worth_another_try_at_once() {
    let held = || {
        let e = SubstrateError::LoopHeld {
            dev: "/dev/loop7".into(),
            waited: Duration::from_millis(100),
        };
        // As `there` and the copier pass it on.
        let e = anyhow::Error::new(e).context("records");
        e.context("moving the app")
    };
    assert!(matches!(why_not(held(), false), NotFrozen::Briefly(_)));
    assert!(matches!(why_not(held(), true), NotFrozen::Stopping));
    // Somebody who has it for longer: in no hurry, and the disk isn't at fault.
    let lease = || SubstrateError::LeaseHeld { scope: ID.into() };
    for e in [InUse("the VM is busy").into(), anyhow::Error::new(lease())] {
        let e = why_not(e.context("the copy"), false);
        assert!(matches!(e, NotFrozen::InUse(_)), "{e:?}");
    }
    let other = SubstrateError::Backend("also on the image".into());
    let other = why_not(other.into(), false);
    assert!(matches!(other, NotFrozen::Failed(_)));
}

/// `ID`'s VM as one that was just asked, and whose agent knows of no disk.
async fn asked(h: &Host) -> Option<Baseline> {
    let incarnation = h.plat().await.vm_incarnations.current(ID)?;
    let known = Known::Unsaid;
    Some(Baseline { incarnation, known })
}

/// Asked again under the lock, as what was asked for before it may be another VM's.
#[tokio::test]
async fn only_the_vm_that_was_asked_is_moved() {
    let h = Host::new();
    let c = copier(&h).await;
    let _vm = h.run_vm(ID).await;
    let fc = h.plat().await.vms[ID].process().unwrap();
    let take = async |before| {
        let (c, lock) = (c.clone(), h.plat().await.vm_locks.try_lock(ID).unwrap());
        spawn_blocking(move || c.take(&lock, before)).await.unwrap()
    };
    let before = asked(&h).await;
    let far = |e: anyhow::Error| assert!(!e.is::<NoAnswer>(), "{e:#}");
    far(take(before).await.err().expect("it is on no loop"));
    assert!(take(None).await.unwrap().is_none(), "nobody asked it");
    h.plat().await.vm_incarnations.commit(ID);
    assert!(take(before).await.unwrap().is_none(), "another VM");

    // It hung after an earlier move: neither asked nor given devices, and refused under the lock too.
    let checks = h.plat().await.disk_checks.clone();
    crate::disk_health::mover::tests::hung(&checks, ID, &fc);
    let e = take(asked(&h).await).await.err().unwrap();
    assert_eq!(e.downcast_ref(), Some(&Refused::Hung), "{e:#}");
    let guest = h.guest(ID, &[]).await;
    let Err(NotFrozen::Refused(Refused::Hung)) = c.freeze(ID).await else {
        panic!("moved again, or a failure");
    };
    assert!(!guest.was_asked("disk="));
    // Asleep, it is copied as any other: as far as it gets here.
    h.plat().await.vms.remove(ID);
    h.plat().await.disk_tokens.remove(ID);
    far(take(None).await.err().unwrap());
}

/// An agent that knows nothing of disks is no reason not to copy. Its guest is flushed as before.
#[tokio::test]
async fn an_older_agent_stops_no_copy() {
    let h = Host::new();
    let c = copier(&h).await;
    let _vm = h.run_vm(ID).await;
    let guest = h.guest(ID, &[]).await;
    let before = c.before_the_move(ID, Instant::now()).await.unwrap();
    assert_eq!(before, asked(&h).await);
    assert!(guest.was_asked("disk=") && guest.was_asked("/_jkbase/sync"));
    // Nor is one that nobody can ask.
    h.unallocate(ID).await;
    let before = c.before_the_move(ID, Instant::now()).await.unwrap();
    assert_eq!(before.unwrap().known, Known::CutOff);
    // In somebody's hands: later.
    let _lock = h.plat().await.vm_locks.try_lock(ID);
    let busy = c.before_the_move(ID, Instant::now()).await.unwrap_err();
    assert!(matches!(why_not(busy, false), NotFrozen::InUse(_)));
}

/// By the look before anything is prepared, and by the one under the lock: a jail changes neither.
#[tokio::test]
async fn a_jailed_vm_is_taken_on_as_any_other() {
    let h = Host::new();
    let c = copier(&h).await;
    let vm = h.run_vm(ID).await;
    let take = async || {
        let (c, lock) = (c.clone(), h.plat().await.vm_locks.try_lock(ID).unwrap());
        let before = asked(&h).await;
        let taken = spawn_blocking(move || c.take(&lock, before)).await.unwrap();
        format!("{:#}", taken.err().unwrap())
    };
    let (agent, plain) = (c.agent_of(ID).await.unwrap(), take().await);

    let jail = JailConfig {
        jailer_bin: "/bin/jailer".into(),
        id: ID.into(),
        uid: 200_002,
        chroot_base: h.dir.path().join("jail"),
        cgroup_mount: "/sys/fs/cgroup".into(),
        parent_cgroup: "jkbase-mail".into(),
        api_socket: Default::default(),
        memory_max_bytes: 640 << 20,
        swap_max_bytes: 0,
        cpu_max: "100000 100000".into(),
        pids_max: 32,
        ram_snapshots: false,
    };
    let run = h.dir.path().join("run");
    let fc = h.plat().await.vms[ID].process().unwrap();
    let jailed = VmInstance::adopt_unchecked_jail(ID, &jail, &run, fc.pid, fc.starttime);
    h.plat().await.vms.insert(ID.into(), jailed.unwrap());
    assert_eq!(c.agent_of(ID).await.unwrap(), agent);
    assert_eq!(take().await, plain);
    drop(vm);
}

/// The platform's own look, under the lock: neither a disk whose last VM isn't proven dead nor one
/// that failed to freeze costs anybody the lease.
#[tokio::test]
async fn a_disk_that_may_be_in_use_isnt_taken_for_a_sleeping_one() {
    let h = Host::new();
    let c = copier(&h).await;
    asleep(&h, b"disk");
    let take = async || {
        let (c, lock) = (c.clone(), h.plat().await.vm_locks.try_lock(ID).unwrap());
        let taken = spawn_blocking(move || c.take(&lock, None)).await.unwrap();
        taken.err().unwrap()
    };
    let in_use = |e: anyhow::Error, says: &str| {
        assert!(format!("{e:#}").contains(says), "{e:#}");
        matches!(why_not(e, false), NotFrozen::InUse(_))
    };
    // Given up by a boot that is over again: nothing is prepared any more.
    assert!(in_use(take().await, "gave way"));
    let lease = h.plat().await.lease.clone();
    let token = lease.acquire(ID, "test-host", DISK_LEASE_TTL).await;
    let token = token.expect("the copier's was released");
    assert!(in_use(take().await, "held"));
    h.plat().await.disk_tokens.insert(ID.into(), token);
    assert!(in_use(take().await, "may still write"));
}

/// A copy never keeps an app awake: it waits for the lock without calling the sleep off.
#[tokio::test]
async fn waiting_for_the_lock_calls_no_sleep_off() {
    let h = Host::new();
    let c = copier(&h).await;
    let (lock, calls) = {
        let mut plat = h.plat().await;
        let lock = plat.vm_locks.try_lock(ID).unwrap();
        (lock, plat.sleeps.begin(ID).unwrap())
    };
    let busy = c.lock(ID, Duration::from_millis(250)).await.err().unwrap();
    assert!(matches!(why_not(busy, false), NotFrozen::InUse(_)));
    let called_off = tokio::time::timeout(Duration::from_millis(50), calls.wanted()).await;
    assert!(called_off.is_err());
    let waits = tokio::spawn({
        let c = c.clone();
        async move { c.lock(ID, SOON).await.is_ok() }
    });
    drop(lock);
    assert!(waits.await.unwrap());
    // A server that goes waits for nobody.
    let lock = h.plat().await.vm_locks.try_lock(ID);
    c.copies(ID).close();
    let asked = Instant::now();
    assert!(c.lock(ID, SOON).await.is_err());
    assert!(asked.elapsed() < SOON / 2);
    drop(lock);
}

/// The lease stays taken only if a copy that goes on has it.
#[test]
fn a_lease_is_never_left_behind() {
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let lease = FlockLease::open(dir.path(), "host").unwrap();
    let is_free = || {
        let token = rt.block_on(lease.acquire(ID, "host", DISK_LEASE_TTL));
        let token = token.expect("released");
        rt.block_on(lease.release(&token)).unwrap();
    };
    let on = (rt.handle(), &lease as &dyn Lease);
    let run = |keep: fn(FenceToken) -> Option<FenceToken>, work: fn() -> Result<u8>| {
        leased(on, (ID, "host"), keep, work)
    };
    assert!(run(|_| panic!("kept"), || bail!("no")).is_err());
    is_free();
    assert!(run(|_| panic!("kept"), || panic!("in the work")).is_err());
    is_free();
    assert!(run(Some, || Ok(1)).is_err(), "the copy didn't take it");
    is_free();
    assert_eq!(run(|_| None, || Ok(1)).unwrap(), 1);
    assert!(run(|_| None, || Ok(1)).is_err(), "the copy has it");
}

fn main_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("the-main-runtime")
        .enable_all()
        .build()
        .unwrap()
}

fn is_on_main() -> bool {
    std::thread::current().name() == Some("the-main-runtime")
}

/// A holding that says on `ended` that its end came to its end, on the right threads.
fn holding(main: &tokio::runtime::Runtime) -> (Box<Holding>, mpsc::Receiver<bool>) {
    holding_with(main, None)
}

fn holding_with(
    main: &tokio::runtime::Runtime,
    look: Option<Look>,
) -> (Box<Holding>, mpsc::Receiver<bool>) {
    let (say, ended) = mpsc::channel();
    let end = async move {
        let here = is_on_main();
        tokio::time::sleep(Duration::from_millis(50)).await;
        say.send(here)?;
        Ok(())
    };
    let exact = || match is_on_main() {
        true => Ok(()),
        false => bail!("on the job's thread"),
    };
    (
        Box::new(Holding::new(main.handle(), ID, exact, look, end)),
        ended,
    )
}

/// Ended, dropped, or its end not waited for: it ends once, on the main runtime.
#[test]
fn a_snapshot_ends_once_whatever_becomes_of_the_copy() {
    let (main, job) = (main_runtime(), tokio::runtime::Runtime::new().unwrap());
    let once = |ended: mpsc::Receiver<bool>, how: &str| {
        assert_eq!(ended.recv_timeout(SOON), Ok(true), "{how}");
        assert!(ended.recv_timeout(SOON).is_err(), "{how}: twice");
    };
    let (hold, ended) = holding(&main);
    job.block_on(async {
        hold.still_exact().await.unwrap();
        hold.end().await.unwrap();
    });
    once(ended, "ended");

    let (hold, ended) = holding(&main);
    drop(hold);
    once(ended, "dropped");

    let (hold, ended) = holding(&main);
    drop(hold.end());
    once(ended, "its end never polled");

    let (hold, ended) = holding(&main);
    let panicked = job.block_on(job.spawn(async move {
        let _hold = hold;
        panic!("the copy");
    }));
    assert!(panicked.is_err());
    once(ended, "panicked");
}

/// It says how the guest was, and ends all the same. One that slept was asked nothing.
#[test]
fn a_guest_that_hangs_voids_its_copy_and_not_its_end() {
    let (main, job) = (main_runtime(), tokio::runtime::Runtime::new().unwrap());
    let (hold, _ended) = holding(&main);
    job.block_on(hold.guest_was_well()).unwrap();
    let look = main.block_on(async { crate::disk_health::mover::tests::hangs() });
    let (hold, ended) = holding_with(&main, Some(look));
    let e = job.block_on(hold.guest_was_well()).unwrap_err();
    assert!(e.is::<NoAnswer>(), "{e:#}");
    job.block_on(hold.end()).unwrap();
    assert_eq!(ended.recv_timeout(SOON), Ok(true));
}

/// The way back can heal a hang. It waits until that is told, whether or not anybody asked how the guest
/// was: a disk read in no time, and one whose reading failed.
#[tokio::test(start_paused = true)]
async fn a_hang_that_the_way_back_heals_is_still_told() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let sub = tracing_subscriber::fmt().with_writer(Arc::new(log.reopen().unwrap()));
    let _on = jkbase_test_log::capture(sub.finish());
    let pid = std::process::id();
    let starttime = crate::adoption::proc_starttime(pid).unwrap();
    let fc = FcProcess { pid, starttime };
    let copy = async |is_asked: bool| {
        let (_dir, shared) = crate::disk_health::mover::tests::shared();
        let healed = Arc::new(AtomicBool::new(false));
        let look = crate::disk_health::mover::tests::hangs_until(&shared, ID, fc, healed.clone());
        let began = tokio::time::Instant::now();
        let way_back = async move {
            healed.store(true, Ordering::SeqCst);
            Ok(())
        };
        let main = Handle::current();
        let hold = Box::new(Holding::new(&main, ID, || Ok(()), Some(look), way_back));
        if is_asked {
            let e = hold.guest_was_well().await.unwrap_err();
            assert!(e.is::<NoAnswer>(), "{e:#}");
        }
        hold.end().await.unwrap();
        assert!(began.elapsed() <= SETTLES);
        let moves = crate::disk_health::mover::tests::moves_of(&shared);
        assert_eq!(moves.may_move(&fc), Err(Refused::Hung));
        assert_eq!(counted(moves), 1);
    };
    let both = async {
        copy(true).await;
        copy(false).await;
    };
    tokio::task::LocalSet::new().run_until(both).await;
    let said = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(said.matches("doesn't answer since it was moved").count(), 2);
}

/// What a caller that is gone, or tired of waiting, asked for is made all the same and then dropped,
/// which ends it.
#[test]
fn what_is_made_for_nobody_is_ended() {
    let (main, job) = (main_runtime(), tokio::runtime::Runtime::new().unwrap());
    for within in [None, Some(Duration::from_millis(20))] {
        let (hold, ended) = holding(&main);
        let (go, may_go) = tokio::sync::oneshot::channel::<()>();
        let freeze = async move {
            let _ = may_go.await;
            Ok(hold)
        };
        let asked = on_main(main.handle(), within.unwrap_or(SOON), freeze);
        match within {
            None => drop(asked),
            Some(_) => assert!(job.block_on(asked).is_err()),
        }
        assert!(ended.recv_timeout(Duration::from_millis(100)).is_err());
        go.send(()).unwrap();
        assert_eq!(ended.recv_timeout(SOON), Ok(true), "{within:?}");
    }
}

#[test]
fn a_panic_is_an_error_to_the_job() {
    let (main, job) = (main_runtime(), tokio::runtime::Runtime::new().unwrap());
    let work = async { panic!("in a call") };
    let asked = on_main::<()>(main.handle(), SOON, work);
    assert!(job.block_on(asked).is_err());
}

#[tokio::test]
async fn without_off_host_backups_nothing_is_offered() {
    let h = Host::new();
    assert!(!serve(None, &h.planes.platform).await);
}
