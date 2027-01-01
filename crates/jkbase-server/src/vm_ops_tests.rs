//! Races of deploy, delete, database drop and visitors for one VM, and callers that hang up. A
//! process stands in for the Firecracker: killed, but not reaped by the test, it is one that won't
//! die. The deploys end at a tree no image can be built of, past the old VM's end.

use super::*;
use crate::self_fence::{Fenced, self_fence_project};
use crate::vm_test_host::{Host, SOON, project};
use jkbase_control::store::SnapshotMeta;

/// Start `op`, then hang up while it is still at work.
async fn hang_up<T>(op: impl Future<Output = T>) {
    let ended = tokio::time::timeout(SOON, op).await;
    assert!(ended.is_err(), "ended before the caller hung up");
}

fn is_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<DeployRefused>().is_some()
}

#[tokio::test]
async fn a_deploy_whose_client_hangs_up_in_the_queue_still_runs() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    hang_up(h.deploy("vmops-a")).await;
    drop(held);
    h.stopping("vmops-a").await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_settled("vmops-a").await;
}

#[tokio::test]
async fn an_operation_whose_client_hangs_up_during_the_stop_still_ends() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    hang_up(h.deploy("vmops-a")).await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_settled("vmops-a").await;

    let child = h.run_vm("vmops-a").await;
    hang_up(h.teardown("vmops-a")).await;
    drop(child);
    h.free("vmops-a").await;
    h.assert_gone("vmops-a").await;

    let child = h.run_vm("vmops-a.db").await;
    hang_up(h.drop_db("vmops-a")).await;
    drop(child);
    h.free("vmops-a.db").await;
    h.assert_gone("vmops-a.db").await;
}

/// A Firecracker that won't die holds up its own project only.
#[tokio::test]
async fn a_stuck_stop_does_not_stall_another_project() {
    for op in ["deploy", "delete", "db drop"] {
        let h = Host::new();
        let id = if op == "db drop" {
            "vmops-a.db"
        } else {
            "vmops-a"
        };
        let stuck = h.run_vm(id).await;
        let at_work = match op {
            "deploy" => tokio::spawn(h.deploy("vmops-a")),
            "delete" => tokio::spawn(h.teardown("vmops-a")),
            _ => {
                let dropped = h.drop_db("vmops-a");
                tokio::spawn(async move { dropped.await.map(|_| ()) })
            }
        };
        h.stopping(id).await;

        let reaper = h.run_vm("vmops-b").await.dies_when_killed();
        let done = tokio::time::timeout(Duration::from_secs(5), h.deploy("vmops-b")).await;
        assert!(done.is_ok(), "{op}: the other project's deploy is held up");
        h.assert_settled("vmops-b").await;
        assert!(!at_work.is_finished(), "{op}: the VM isn't dead yet");
        reaper.join().unwrap();
        drop(stuck);
        let _ = at_work.await.unwrap();
    }
}

/// A delete during a deploy waits for it, then removes what it left.
#[tokio::test]
async fn a_delete_waits_for_the_deploy() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let deploy = tokio::spawn(h.deploy("vmops-a"));
    h.stopping("vmops-a").await;
    let delete = tokio::spawn(h.teardown("vmops-a"));
    tokio::time::sleep(SOON).await;
    assert!(!delete.is_finished());
    assert!(h.image("vmops-a").exists(), "destroyed under a live VM");
    drop(child);
    assert!(deploy.await.unwrap().is_err());
    delete.await.unwrap().unwrap();
    h.assert_gone("vmops-a").await;
}

/// A deploy that queued behind the delete of its project is refused, whoever has the id by then.
#[tokio::test]
async fn a_deploy_queued_behind_a_delete_is_refused() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let delete = tokio::spawn(h.teardown("vmops-a"));
    h.stopping("vmops-a").await;
    let (commit, mut committed) = DeployCommit::channel();
    let deploy = deploy(h.planes.clone(), "vmops-a".into(), commit);
    let deploy = tokio::spawn(deploy);
    tokio::time::sleep(SOON).await;
    {
        let plat = h.plat().await;
        plat.store.delete_project("vmops-a").unwrap();
        plat.store.create_project(&project("vmops-a")).unwrap();
    }
    drop(child);
    delete.await.unwrap().unwrap();
    let e = deploy.await.unwrap().unwrap_err();
    assert!(is_refusal(&e), "{e:#}");
    assert!(e.to_string().contains("deleted meanwhile"), "{e:#}");
    assert!(committed.try_recv().is_err());
    h.assert_gone("vmops-a").await;
}

#[tokio::test]
async fn a_second_deploy_begins_when_the_first_has_ended() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let first = tokio::spawn(h.deploy("vmops-a"));
    h.stopping("vmops-a").await;
    let (commit, mut committed) = DeployCommit::channel();
    let second = tokio::spawn(deploy(h.planes.clone(), "vmops-a".into(), commit));
    tokio::time::sleep(SOON).await;
    assert!(committed.try_recv().is_err(), "both at once");
    drop(child);
    assert!(first.await.unwrap().is_err());
    assert!(second.await.unwrap().is_err());
    assert!(committed.try_recv().is_ok());
    h.assert_settled("vmops-a").await;
}

/// Out of patience: refused, so that the control plane undoes the swap, and the old VM runs on.
#[tokio::test(start_paused = true)]
async fn a_deploy_that_never_gets_its_turn_is_refused_untouched() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    let (commit, mut committed) = DeployCommit::channel();
    let e = deploy(h.planes.clone(), "vmops-a".into(), commit).await;
    let e = e.unwrap_err();
    assert!(is_refusal(&e), "{e:#}");
    assert!(committed.try_recv().is_err());
    assert_eq!(h.state("vmops-a").await, Some(VmLifecycle::Running));
    assert!(h.plat().await.vms.contains_key("vmops-a"));
    drop(held);
    drop(child);
}

/// The database VM of a deploy and its drop: neither touches it while the other has it.
#[tokio::test(start_paused = true)]
async fn a_db_drop_and_a_db_boot_keep_out_of_each_other() {
    let h = Host::new();
    let child = h.run_vm("vmops-a.db").await;
    let held = h.plat().await.vm_locks.try_lock("vmops-a.db");
    assert_eq!(h.drop_db("vmops-a").await.unwrap(), DbDropOutcome::Busy);
    let e = crate::db_vm::boot_db_vm("vmops-a", &h.live("vmops-a"), &h.planes.platform, None).await;
    let e = e.unwrap_err();
    assert!(!is_refusal(&e), "past the app's commit point: {e:#}");
    assert!(
        h.teardown("vmops-a").await.is_err(),
        "retried by the tombstone"
    );
    let plat = h.plat().await;
    assert!(plat.vms.contains_key("vmops-a.db"));
    assert!(plat.disk_tokens.contains_key("vmops-a.db"));
    assert!(h.image("vmops-a.db").exists());
    drop((plat, held));
    drop(child);
}

/// Whatever its role: a delete doesn't touch a VM of the project that another operation has, and a
/// failed deploy doesn't settle one.
#[tokio::test(start_paused = true)]
async fn every_vm_of_a_project_is_taken_down_under_its_own_lock() {
    for role in VmRole::ALL {
        let h = Host::new();
        let id = vm_id("vmops-a", *role);
        let child = h.run_vm(&id).await;
        // As a boot at work leaves it, which a deploy that fails would settle.
        {
            let mut plat = h.plat().await;
            plat.vms.remove(&id);
            plat.vm_incarnations.retire(&id);
        }
        let held = h.plat().await.vm_locks.try_lock(&id);
        assert!(h.teardown("vmops-a").await.is_err(), "{id}");
        h.unbootable("vmops-a").await;
        assert!(h.deploy("vmops-a").await.is_err(), "{id}");
        assert_eq!(h.state(&id).await, Some(VmLifecycle::Running), "{id}");
        assert!(h.plat().await.disk_tokens.contains_key(&id), "{id}");
        assert!(h.image(&id).exists(), "{id}");
        drop((held, child));
    }
}

/// A failed deploy settles its database VM's state only if nobody else has that VM.
#[tokio::test]
async fn a_failed_deploy_leaves_a_db_drop_alone() {
    let h = Host::new();
    let child = h.run_vm("vmops-a.db").await;
    let dropped = tokio::spawn(h.drop_db("vmops-a"));
    h.stopping("vmops-a.db").await;
    h.unbootable("vmops-a").await;
    assert!(h.deploy("vmops-a").await.is_err());
    assert_eq!(h.state("vmops-a.db").await, Some(VmLifecycle::Running));
    drop(child);
    assert_eq!(dropped.await.unwrap().unwrap(), DbDropOutcome::Dropped);
    h.assert_gone("vmops-a.db").await;
}

/// The lost lease of a VM that is being stopped: the disk isn't detached under it.
#[tokio::test]
async fn a_self_fence_leaves_a_vm_that_is_being_stopped() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    let token = h.plat().await.disk_tokens["vmops-a"].clone();
    let deploy = tokio::spawn(h.deploy("vmops-a"));
    h.stopping("vmops-a").await;
    let (platform, routing) = (&h.planes.platform, &h.planes.routing);
    let fenced = self_fence_project(platform, routing, "vmops-a", &token).await;
    assert_eq!(fenced, Fenced::KilledOnly);
    assert!(h.plat().await.disk_tokens.contains_key("vmops-a"));
    drop(child);
    let _ = deploy.await.unwrap();
    h.assert_settled("vmops-a").await;
}

/// A visitor who queued behind a delete, or asks for a database VM nobody deployed, boots nothing.
#[tokio::test]
async fn a_visitor_does_not_deploy_what_is_gone() {
    let h = Host::new();
    std::fs::create_dir_all(h.live("vmops-a")).unwrap();
    let held = h.plat().await.vm_locks.try_lock("vmops-a");
    let (woken, ()) = tokio::join!(h.wake("vmops-a"), async {
        tokio::time::sleep(SOON).await;
        std::fs::remove_dir(h.live("vmops-a")).unwrap();
        drop(held);
    });
    assert!(matches!(woken, Err(WakeError::Gone(_))), "{woken:?}");
    std::fs::create_dir_all(h.live("vmops-a")).unwrap();
    assert!(h.wake("vmops-a.db").await.is_err());
    let plat = h.plat().await;
    assert!(plat.vm_states.is_empty() && plat.wake_failures.is_empty());
    assert!(plat.vm_locks.try_lock("vmops-a").is_some());
}

/// The deploy inside a wake: no deadlock on the lock the wake already holds, and it goes on when the
/// visitor hangs up. Its failure throttles the visitors behind it.
#[tokio::test]
async fn a_wake_that_must_deploy_outlives_its_visitor() {
    let h = Host::new();
    let child = h.run_vm("vmops-a").await;
    // Without an allocation the wake is a deploy, whatever snapshot there is.
    h.unallocate("vmops-a").await;
    let files = ["snapshot", "mem"].map(|f| h.dir.path().join(f));
    let image = h.dir.path().join("content-images/vmops-a.ext4");
    std::fs::create_dir_all(image.parent().unwrap()).unwrap();
    for f in files.iter().chain([&image]) {
        std::fs::write(f, b"x").unwrap();
    }
    {
        let mut plat = h.plat().await;
        let asleep = VmLifecycle::Hibernated;
        plat.vm_states.insert("vmops-a".into(), asleep);
        let meta = SnapshotMeta {
            project_id: "vmops-a".into(),
            snapshot_path: files[0].to_string_lossy().into_owned(),
            mem_file_path: files[1].to_string_lossy().into_owned(),
            created_at: 0,
            vcpu_count: 1,
            mem_size_mib: 1024,
            base_rootfs_hash: None,
            rootfs_hash_v2: None,
            deployment_version: None,
            unconfirmed: false,
        };
        plat.store.save_snapshot_meta(&meta).unwrap();
    }
    hang_up(h.wake("vmops-a")).await;
    assert!(!h.plat().await.vms.contains_key("vmops-a"), "not begun");
    drop(child);
    h.free("vmops-a").await;
    let plat = h.plat().await;
    assert!(!plat.vms.contains_key("vmops-a"));
    assert!(plat.wake_failures.contains_key("vmops-a"));
}

/// The next request finds it asleep, not routed to nobody.
#[tokio::test]
async fn a_deploy_that_panics_leaves_no_route() {
    let (h, id) = (Host::new(), "vmops-panic");
    let (_guest, disk) = h.sleeping(id, &[]).await;
    h.wake(id).await.unwrap();
    disk.panics.store(true, std::sync::atomic::Ordering::SeqCst);
    let e = h.deploy(id).await.unwrap_err();
    assert!(e.to_string().contains("panicked"), "{e:#}");
    assert!(!is_refusal(&e), "past its commit point");
    assert!(!h.routed(id).await);
    assert_eq!(h.state(id).await, Some(VmLifecycle::Hibernated));
    h.wake(id).await.unwrap();
    h.assert_up(id).await;
}

/// `Running`, but its handle is gone: a visitor isn't sent to an address where nobody answers.
#[tokio::test]
async fn what_a_failed_drop_left_is_cleared_by_the_next_visitor() {
    let (h, id) = (Host::new(), "vmops-drop.db");
    h.sleeping(id, &[]).await;
    h.wake(id).await.unwrap();
    let vm = h.plat().await.vms.remove(id).unwrap();
    std::mem::forget(vm);
    h.wake(id).await.unwrap();
    assert_eq!(h.starts(), 2);
    h.assert_up(id).await;
}

/// What the guest wrote last is on its disk before its Firecracker is killed.
#[tokio::test]
async fn a_deploy_syncs_the_old_vms() {
    for id in ["vmops-a", "vmops-a.db"] {
        let h = Host::new();
        let reaper = h.run_vm(id).await.dies_when_killed();
        let guest = h.guest(id, &["/_jkbase/sync"]).await;
        let (platform, tree) = (h.planes.platform.clone(), h.live("vmops-a"));
        let deploy = h.deploy("vmops-a");
        let ended = tokio::spawn(async move {
            match id {
                "vmops-a" => deploy.await,
                _ => crate::db_vm::boot_db_vm("vmops-a", &tree, &platform, None).await,
            }
        });
        h.stopping(id).await;
        tokio::time::sleep(SOON).await;
        assert!(guest.was_asked("/_jkbase/sync"), "{id}: never synced");
        assert!(!reaper.is_finished(), "{id}: killed before it synced");
        guest.let_go();
        // Neither has content to boot from.
        assert!(ended.await.unwrap().is_err());
        assert!(!h.plat().await.vms.contains_key(id));
    }
}

/// The visits a VM was handed end once it is dead, whatever ends it, and those of the next one don't.
#[tokio::test]
async fn visits_end_with_their_vm() {
    for op in ["deploy", "delete"] {
        let h = Host::new();
        let child = h.run_vm("vmops-a").await;
        let ends = h.plat().await.vm_ends.clone();
        let (visits, others) = (ends.life("vmops-a"), ends.life("vmops-b"));
        let ended = match op {
            "deploy" => tokio::spawn(h.deploy("vmops-a")),
            _ => tokio::spawn(h.teardown("vmops-a")),
        };
        h.stopping("vmops-a").await;
        tokio::time::sleep(SOON).await;
        assert!(!visits.has_stopped(), "{op}: it isn't dead yet");
        // Only a deploy has a next one to wait for.
        assert_eq!(ends.life("vmops-a").in_gap(), op == "deploy");
        drop(child);
        let _ = ended.await.unwrap();
        assert!(visits.has_stopped() && visits.over().is_cancelled(), "{op}");
        let next = ends.life("vmops-a");
        assert!(!next.in_gap() && !next.has_stopped() && !others.has_stopped());
    }
}
