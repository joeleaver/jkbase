//! Wakes against each other, a hibernation, a deploy and a delete, and what a visitor that leaves or a
//! boot that panics leaves behind. The Firecracker is a script, its API and the guest agent are the
//! test's, and so is the disk: each can be held up at the point a test is about.

use super::*;
use crate::ha_lease::DISK_LEASE_TTL;
use crate::hibernate::{Why, hibernate_if_free};
use crate::vm_test_host::{ATTACH, Disk, Guest, Host, SOON, project, until};
use std::sync::atomic::Ordering::SeqCst;

const START: &str = "/actions";

impl Host {
    async fn hibernate(&self, id: &str) -> bool {
        let p = &self.planes;
        hibernate_if_free(id, &p.platform, &p.routing, &p.shipper, Why::MustStop).await
    }

    /// A wake of `id`, held up at `at`.
    async fn waking(
        &self,
        id: &str,
        at: &'static str,
    ) -> (JoinHandle<Result<String, WakeError>>, Arc<Guest>, Arc<Disk>) {
        let (guest, disk) = self.sleeping(id, &[at]).await;
        let woken = tokio::spawn(self.wake(id));
        until(at, async || match at {
            ATTACH => disk.attaching.load(SeqCst),
            _ => guest.was_asked(at),
        })
        .await;
        (woken, guest, disk)
    }

    /// Asleep, and nothing holds it back from the next boot.
    async fn assert_down(&self, id: &str) {
        self.free(id).await;
        assert!(!self.routed(id).await && !self.record(id).exists());
        let plat = self.plat().await;
        assert!(!plat.vm_states.contains_key(id) && !plat.vms.contains_key(id));
        assert!(!plat.disk_tokens.contains_key(id) && !plat.fc_stopping.contains_key(id));
        let lease = plat.lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
        let lease = lease.expect("the lease is free");
        plat.lease.release(&lease).await.unwrap();
        assert!(!runs(id));
    }
}

/// Whether a Firecracker of `id` is there.
fn runs(id: &str) -> bool {
    let pattern = crate::vm_identity::fc_sock_pkill_pattern(id);
    let found = std::process::Command::new("pgrep")
        .args(["-f", &pattern])
        .output();
    !found.unwrap().stdout.is_empty()
}

#[tokio::test]
async fn many_visitors_boot_the_vm_once() {
    for id in ["wake-once", "wake-once.db"] {
        let h = Host::new();
        let (first, guest, disk) = h.waking(id, ATTACH).await;
        let behind: Vec<_> = (0..200).map(|_| tokio::spawn(h.wake(id))).collect();
        tokio::time::sleep(SOON).await;
        assert!(behind.iter().all(|v| !v.is_finished()));
        disk.go.add_permits(1000);
        let ip = first.await.unwrap().unwrap();
        for visitor in behind {
            assert_eq!(visitor.await.unwrap().unwrap(), ip);
        }
        assert_eq!(h.starts(), 1);
        // Those behind look at the state, they don't probe the VM one after the other.
        assert!(!guest.was_asked("/_jkbase/health"));
        h.assert_up(id).await;
    }
}

/// Also while a deploy or a hibernation that skips it has the lock.
#[tokio::test]
async fn a_running_vm_is_answered_without_its_lock() {
    let h = Host::new();
    let _child = h.run_vm("vmops-a").await;
    std::fs::create_dir_all(h.live("vmops-a")).unwrap();
    let _held = h.plat().await.vm_locks.try_lock("vmops-a");
    let woken = tokio::time::timeout(SOON, h.wake("vmops-a")).await;
    assert_eq!(woken.expect("it queues").unwrap(), "192.0.2.1");
}

/// The hibernation skips a VM that boots, and a visitor waits for the hibernation, then wakes it.
#[tokio::test]
async fn a_wake_and_a_hibernation_take_turns() {
    let (h, id) = (Host::new(), "wake-hib");
    let (guest, disk) = h.sleeping(id, &[ATTACH, "/snapshot/create"]).await;
    let woken = tokio::spawn(h.wake(id));
    until("attach", async || disk.attaching.load(SeqCst)).await;
    assert!(!h.hibernate(id).await);
    disk.go.add_permits(1000);
    woken.await.unwrap().unwrap();
    h.assert_up(id).await;

    let (slept, woken, ()) = tokio::join!(h.hibernate(id), h.wake_later(id), async {
        until("snapshot", async || guest.was_asked("/snapshot/create")).await;
        tokio::time::sleep(SOON).await;
        assert_eq!(h.starts(), 1, "beside the paused VM");
        guest.let_go();
    });
    assert!(slept);
    woken.unwrap();
    assert_eq!(h.starts(), 2);
    h.assert_up(id).await;
}

impl Host {
    async fn wake_later(&self, id: &str) -> Result<String, WakeError> {
        until("hibernating", async || {
            self.state(id).await == Some(VmLifecycle::Hibernating)
        })
        .await;
        self.wake(id).await
    }
}

#[tokio::test]
async fn a_deploy_waits_for_the_wake() {
    let (h, id) = (Host::new(), "wake-deploy");
    let (woken, guest, _disk) = h.waking(id, START).await;
    let (commit, mut committed) = DeployCommit::channel();
    let deploy = tokio::spawn(deploy(h.planes.clone(), id.into(), commit));
    tokio::time::sleep(SOON).await;
    assert!(committed.try_recv().is_err(), "both at once");
    // No image can be built there: the deploy ends once it has stopped the woken VM.
    std::fs::write(h.dir.path().join("content-images"), "").unwrap();
    guest.let_go();
    woken.await.unwrap().unwrap();
    assert!(deploy.await.unwrap().is_err());
    h.assert_settled(id).await;
    assert!(!runs(id));
}

/// The delete waits for the wake and removes its VM. Those queued behind it find nothing to wake, also
/// if the id has a new owner by then.
#[tokio::test]
async fn a_delete_waits_for_the_wake() {
    for reused in [false, true] {
        let (h, id) = (Host::new(), "wake-delete");
        let (woken, guest, _disk) = h.waking(id, START).await;
        let delete = tokio::spawn(h.teardown(id));
        tokio::time::sleep(SOON).await;
        let behind = tokio::spawn(h.wake(id));
        tokio::time::sleep(SOON).await;
        assert!(!delete.is_finished());
        {
            let plat = h.plat().await;
            plat.store.delete_project(id).unwrap();
            if reused {
                plat.store.create_project(&project(id)).unwrap();
            }
        }
        guest.let_go();
        assert!(woken.await.unwrap().is_err(), "booted for one that is gone");
        delete.await.unwrap().unwrap();
        let e = format!("{:?}", behind.await.unwrap().unwrap_err());
        assert!(e.contains("deleted meanwhile"), "{e}");
        h.assert_gone(id).await;
        assert_eq!(h.starts(), 1);
        assert!(!runs(id));
    }
}

/// In the queue it leaves nothing. Later the boot runs on without it.
#[tokio::test]
async fn a_visitor_may_hang_up_at_any_time() {
    let (h, id) = (Host::new(), "wake-hangup");
    h.sleeping(id, &[]).await;
    let held = h.plat().await.vm_locks.try_lock(id);
    let gone = tokio::time::timeout(SOON, h.wake(id)).await;
    assert!(gone.is_err());
    drop(held);
    h.free(id).await;
    assert_eq!(h.starts(), 0);
    assert_eq!(h.state(id).await, Some(VmLifecycle::Hibernated));

    for at in [ATTACH, "/boot-source", START, "/_jkbase/resync-clock"] {
        let h = Host::new();
        let (woken, guest, disk) = h.waking(id, at).await;
        woken.abort();
        assert!(woken.await.is_err());
        assert!(h.plat().await.vm_locks.try_lock(id).is_none(), "{at}");
        disk.go.add_permits(1000);
        guest.let_go();
        h.free(id).await;
        h.assert_up(id).await;
        assert_eq!(h.starts(), 1, "{at}");
    }
}

/// The visitors behind a boot that fails don't repeat it, and nothing of it stays.
#[tokio::test]
async fn a_failed_boot_throttles_those_behind_it() {
    let (h, id) = (Host::new(), "wake-fails");
    let (first, _guest, disk) = h.waking(id, ATTACH).await;
    let behind = tokio::spawn(h.wake(id));
    tokio::time::sleep(SOON).await;
    std::fs::remove_dir_all(h.dir.path().join("run").join(id)).unwrap();
    std::fs::write(h.dir.path().join("run").join(id), "in the way").unwrap();
    disk.go.add_permits(1000);
    let e = first.await.unwrap().unwrap_err();
    assert!(matches!(e, WakeError::Unavailable(_)), "{e:?}");
    let e = behind.await.unwrap().unwrap_err();
    assert!(matches!(e, WakeError::RateLimited(_)), "{e:?}");
    std::fs::remove_file(h.dir.path().join("run").join(id)).unwrap();
    std::fs::create_dir(h.dir.path().join("run").join(id)).unwrap();
    h.assert_down(id).await;
}

/// A guest whose Firecracker starts but fails later is dead, and its disk let go, before the lock goes
/// or the VM counts as anything but `Waking`: the next one uses the same TAP and disk.
#[tokio::test]
async fn a_boot_refused_at_its_commit_leaves_no_vm() {
    for id in ["wake-refused", "wake-refused.db"] {
        let h = Host::new();
        let (woken, guest, disk) = h.waking(id, START).await;
        let base = crate::vm_identity::base_project_id(id);
        h.plat().await.store.delete_project(base).unwrap();
        assert!(runs(id));
        let stays = disk.stays.lock().await;
        guest.let_go();
        until("dead", async || !runs(id)).await;
        tokio::time::sleep(SOON).await;
        assert_eq!(h.state(id).await, Some(VmLifecycle::Waking), "{id}");
        assert!(h.plat().await.vm_locks.try_lock(id).is_none(), "{id}");
        assert!(!woken.is_finished(), "{id}");
        drop(stays);
        assert!(woken.await.unwrap().is_err());
        h.assert_down(id).await;
        assert!(h.plat().await.wake_failures.contains_key(id), "{id}");
    }
}

#[tokio::test]
async fn what_a_panic_left_is_cleared_by_the_next_visitor() {
    let (h, id) = (Host::new(), "wake-panic");
    let (_guest, disk) = h.sleeping(id, &[]).await;
    disk.panics.store(true, SeqCst);
    let e = h.wake(id).await.unwrap_err();
    assert!(format!("{e:?}").contains("panicked"), "{e:?}");
    assert_eq!(h.state(id).await, Some(VmLifecycle::Waking));
    let e = h.wake(id).await.unwrap_err();
    assert!(matches!(e, WakeError::RateLimited(_)), "{e:?}");
    h.plat().await.wake_failures.clear();
    h.wake(id).await.unwrap();
    h.assert_up(id).await;

    // A hibernation that panicked: its VM may live on, and the disk is leased.
    {
        let mut plat = h.plat().await;
        let vm = plat.vms.remove(id).unwrap();
        plat.vm_states.insert(id.into(), VmLifecycle::Hibernating);
        std::mem::forget(vm);
    }
    h.unroute(id).await;
    h.wake(id).await.unwrap();
    h.assert_up(id).await;
    assert_eq!(h.starts(), 2);
    let pattern = crate::vm_identity::fc_sock_pkill_pattern(id);
    let out = std::process::Command::new("pgrep")
        .args(["-fc", &pattern])
        .output();
    assert_eq!(out.unwrap().stdout, b"1\n", "two Firecrackers on one disk");
}

/// A deploy gave up on the agent of its new VM: routed once it answers, else booted anew.
#[tokio::test]
async fn a_vm_that_runs_without_a_route_is_picked_up() {
    let (h, id) = (Host::new(), "wake-unrouted");
    h.sleeping(id, &[]).await;
    let ip = h.wake(id).await.unwrap();
    h.unroute(id).await;
    assert_eq!(h.wake(id).await.unwrap(), ip);
    assert_eq!(h.starts(), 1);
    h.assert_up(id).await;

    h.unroute(id).await;
    let silent = {
        let plat = h.plat().await;
        let alloc = plat.store.get_vm_allocation(id).unwrap().unwrap();
        let mut silent = alloc.clone();
        silent.ip = "127.0.0.1:1".into();
        plat.store.save_vm_allocation(&silent).unwrap();
        alloc
    };
    let store = h.plat().await.store.clone();
    let (woken, ()) = tokio::join!(h.wake(id), async {
        until("stopped", async || h.starts() == 2).await;
        store.save_vm_allocation(&silent).unwrap();
    });
    // The second boot read the silent address, too.
    assert!(woken.is_err());
    h.assert_down(id).await;
}

/// The snapshot a shutdown has just written isn't used up by a VM that dies with the server.
#[tokio::test]
async fn no_vm_is_woken_while_the_server_stops() {
    let (h, id) = (Host::new(), "wake-closing");
    h.sleeping(id, &[]).await;
    h.plat().await.closing = true;
    assert!(h.wake(id).await.is_err());
    assert_eq!(h.starts(), 0);
    assert_eq!(h.state(id).await, Some(VmLifecycle::Hibernated));
}

/// A delete, as the control plane does it: the row, the hosts, then the teardown.
async fn delete(h: &Host, id: &str) -> JoinHandle<Result<()>> {
    h.plat().await.store.delete_project(id).unwrap();
    h.unroute(id).await;
    h.planes.domains.write().await.remove(id);
    let teardown = tokio::spawn(h.teardown(id));
    tokio::time::sleep(SOON).await;
    assert!(!teardown.is_finished());
    teardown
}

/// The address goes to the next VM: no route may lead there for the deleted project, whichever way its
/// VM came up while the teardown waited.
#[tokio::test]
async fn a_delete_during_a_wake_leaves_no_route() {
    for deploys in [false, true] {
        let (h, id) = (Host::new(), "wake-ghost");
        let held = if deploys { START } else { "/_jkbase/health" };
        let (guest, _disk) = h.sleeping(id, &[held]).await;
        if deploys {
            h.unallocate(id).await;
        } else {
            h.wake(id).await.unwrap();
            h.unroute(id).await;
        }
        let woken = tokio::spawn(h.wake(id));
        until("held", async || guest.was_asked(held)).await;
        let teardown = delete(&h, id).await;
        guest.let_go();
        let e = format!("{:?}", woken.await.unwrap().unwrap_err());
        assert!(e.contains("deleted or replaced"), "{e}");
        teardown.await.unwrap().unwrap();
        h.assert_gone(id).await;
        assert!(!h.planes.domains.read().await.contains_key(id));
        assert!(!h.routed(id).await && !runs(id));
    }
}

/// An app without a slot is deployed by its visitor.
#[tokio::test]
async fn a_vm_without_an_allocation_is_deployed() {
    let (h, id) = (Host::new(), "wake-anew");
    h.sleeping(id, &[]).await;
    h.unallocate(id).await;
    let ip = h.wake(id).await.unwrap();
    h.assert_up(id).await;
    assert_eq!(h.wake(id).await.unwrap(), ip);
    assert_eq!(h.starts(), 1);
}

/// One missed probe doesn't end a VM that runs.
#[tokio::test]
async fn a_busy_vm_without_a_route_is_not_restarted() {
    let (h, id) = (Host::new(), "wake-busy");
    let (guest, _disk) = h.sleeping(id, &["/_jkbase/health"]).await;
    let ip = h.wake(id).await.unwrap();
    h.unroute(id).await;
    let (woken, ()) = tokio::join!(h.wake(id), async {
        until("probed", async || guest.was_asked("/_jkbase/health")).await;
        tokio::time::sleep(Duration::from_millis(2500)).await;
        guest.let_go();
    });
    assert_eq!(woken.unwrap(), ip);
    assert_eq!(h.starts(), 1);
    h.assert_up(id).await;
}

/// The version it boots is refused meanwhile, its own deploy having waited too long for the lock.
#[tokio::test]
async fn a_vm_of_an_undone_version_is_ended() {
    for before in [None, Some("v0")] {
        let (h, id) = (Host::new(), "wake-undone");
        let (guest, _disk) = h.sleeping(id, &[START, "/_jkbase/sync"]).await;
        let live = h.live(id);
        std::fs::rename(&live, live.with_file_name("v1")).unwrap();
        std::os::unix::fs::symlink("v1", &live).unwrap();
        h.unallocate(id).await;
        let woken = tokio::spawn(h.wake(id));
        until("booting", async || guest.was_asked(START)).await;
        std::fs::remove_file(&live).unwrap();
        if let Some(v) = before {
            std::fs::create_dir(live.with_file_name(v)).unwrap();
            std::os::unix::fs::symlink(v, &live).unwrap();
        }
        guest.go.add_permits(1);
        // What the app wrote at its start is on the disk before the VM is killed.
        until("synced", async || guest.was_asked("/_jkbase/sync")).await;
        tokio::time::sleep(SOON).await;
        assert!(runs(id), "killed before it synced");
        guest.let_go();
        assert!(woken.await.unwrap().is_err());
        assert!(!h.routed(id).await && !runs(id));
        h.assert_settled(id).await;
        // The next wake builds an image from what is live.
        let alloc = h.plat().await.store.get_vm_allocation(id).unwrap();
        assert!(alloc.is_none());
    }
}

/// `live` goes to another version after the boot has begun, and is back when it ends.
#[tokio::test]
async fn a_boot_stays_with_the_version_it_began_with() {
    let (h, id) = (Host::new(), "wake-back");
    h.sleeping(id, &[]).await;
    let live = h.live(id);
    std::fs::remove_dir(&live).unwrap();
    for v in ["v1", "v2"] {
        let tree = live.with_file_name(v);
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("index.html"), format!("the page of {v}")).unwrap();
        let rules = format!(r#"{{"inbound":{{"route":"/in","recipients":["{v}"]}}}}"#);
        std::fs::write(tree.join("_mail.json"), rules).unwrap();
    }
    std::os::unix::fs::symlink("v1", &live).unwrap();
    let data_dir = h.dir.path();
    let tree = live_tree(data_dir, id);
    std::fs::remove_file(&live).unwrap();
    std::os::unix::fs::symlink("v2", &live).unwrap();

    let vm = h.plat().await.vm_locks.try_lock(id).unwrap();
    let generation = h.plat().await.store.project_generation(id).unwrap();
    let commit = DeployCommit::unobserved();
    deploy_locked(&vm, &h.planes, &tree, generation.as_deref(), commit)
        .await
        .unwrap();
    let image = std::fs::read(data_dir.join(format!("content-images/{id}.ext4"))).unwrap();
    let has = |text: &str| image.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(has("the page of v1") && !has("the page of v2"));
    let rules = crate::mail_inbound_host::read_committed_inbound(data_dir, id).unwrap();
    assert!(rules.accepts("v1") && !rules.accepts("v2"));
}
