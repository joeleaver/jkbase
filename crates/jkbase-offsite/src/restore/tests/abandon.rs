//! Restores that are given up, and what the slow tier may delete meanwhile.

use super::super::abandon::{Abandoned, abandon};
use super::*;
use jkbase_control::store::RemoteDeleteRequest;
use jkbase_storage::slow_remote::provider_check::{ORPHAN_GRACE, ProjectStores, check};

impl Down {
    async fn abandon(&self) -> Result<Abandoned> {
        abandon(&self.control, &self.data, PROJECT, now_unix()).await
    }

    fn replaced(&self) -> usize {
        let dir = self.data.join("objectstore-restore/replaced");
        std::fs::read_dir(dir).unwrap().count()
    }
}

/// A project with two copies and files sent since the first.
async fn two_copies() -> (Down, BackupCopy, BackupCopy) {
    let mut u = up().await;
    u.put_sent(&["a", "b"]).await;
    let one = u.copy(CopySchedule::Nightly).await;
    u.put_sent(&["c"]).await;
    let two = u.copy(CopySchedule::Nightly).await;
    (u.stop(), one, two)
}

#[tokio::test]
async fn one_given_up_before_the_exchange_leaves_everything_as_it_was() {
    for at in [Step::Marked, Step::Kept, Step::MovedAside] {
        let (d, one, two) = two_copies().await;
        let (live, used) = (contents(&d.live()).await, d.usage().used());
        assert!(d.abandon().await.is_err(), "nothing to end");
        crash(&d, &one, at).await;
        let e = d.run(&d.host(), request(&two)).await.unwrap_err();
        assert!(e.to_string().contains("--abandon"), "{e:#}");
        let a = d.abandon().await.unwrap();
        assert_eq!((a.exchanged, a.replaced), (false, None), "{at:?}");
        assert!(!d.marker().exists());
        assert_eq!(d.replaced(), 0, "{at:?}");
        assert_eq!(contents(&d.live()).await, live, "{at:?}");
        assert_eq!(d.usage().used(), used, "{at:?}");
        d.restored(&d.host(), &two).await;
    }
}

#[tokio::test]
async fn one_given_up_after_the_exchange_keeps_both_stores_and_counts_once() {
    for at in [Step::Exchanged, Step::Counted, Step::Settled] {
        let (d, one, _) = two_copies().await;
        let (old, used) = (contents(&d.live()).await, d.usage().used());
        crash(&d, &one, at).await;
        let live = contents(&d.live()).await;
        let a = d.abandon().await.unwrap();
        assert!(a.exchanged && !d.marker().exists());
        assert_eq!(contents(&a.replaced.unwrap()).await, old, "{at:?}");
        assert_eq!(contents(&d.live()).await, live, "{at:?}");
        assert_eq!(d.usage().used(), used, "{at:?}");
        d.assert_named_total().await;
        assert!(d.abandon().await.is_err(), "ended");
    }
}

/// Each round's restore has its own nonce, so only file ids can tell what was counted before.
#[tokio::test]
async fn restores_given_up_again_and_again_count_a_file_once() {
    let (d, one, two) = two_copies().await;
    let used = d.usage().used();
    for at in [Step::Exchanged, Step::Counted, Step::Settled] {
        crash(&d, &one, at).await;
        d.abandon().await.unwrap();
        // "c", which only the first replaced store named, is in the tail; the rest are named.
        assert_eq!(d.usage().used(), used, "{at:?}");
    }
    // Named again, it counts there too, and still once in the tail.
    crash(&d, &two, Step::Exchanged).await;
    d.abandon().await.unwrap();
    let both = d.usage();
    assert_eq!((both.named, both.tail.files), (used, 1));
    d.restored(&d.host(), &one).await;
    assert_eq!(d.usage().used(), used);
}

/// Nothing the project's own restore can do applies any more, and its marker stops every other.
#[tokio::test]
async fn a_deleted_projects_unfinished_restore_can_be_ended() {
    for at in [Step::Marked, Step::MovedAside, Step::Exchanged] {
        for again in [false, true] {
            let (d, one, _) = two_copies().await;
            let used = d.usage().used();
            crash(&d, &one, at).await;
            if again {
                d.recreate(TENANT);
            } else {
                d.control.tombstone_project(PROJECT).unwrap().unwrap();
                d.control.clear_project_tombstone(PROJECT).unwrap();
                std::fs::remove_dir_all(d.live()).unwrap();
            }
            let e = d.run(&d.recovery(), request(&one)).await.unwrap_err();
            assert!(e.to_string().contains("--abandon"), "{at:?}: {e:#}");
            assert!(d.marker().exists());
            let a = d.abandon().await.unwrap();
            assert_eq!(a.exchanged, at == Step::Exchanged);
            assert!(!d.marker().exists());
            // The owner's files stay locked, and counted, without the project.
            let after = d.usage().used();
            assert!(
                after.bytes >= used.bytes && after.files >= used.files,
                "{at:?}"
            );
            if again {
                d.restored(&d.recovery(), &one).await;
                assert_eq!(keys(&contents(&d.live()).await), ["bkt/a", "bkt/b"]);
            }
        }
    }
}

#[tokio::test]
async fn only_the_named_projects_own_restore_is_ended() {
    let (d, one, _) = two_copies().await;
    crash(&d, &one, Step::Marked).await;
    let e = abandon(&d.control, &d.data, "other", now_unix()).await;
    assert!(e.unwrap_err().to_string().contains(PROJECT));
    abandon(&d.control, &d.data, "../x", now_unix())
        .await
        .unwrap_err();
    // One this command didn't write is somebody else's to end.
    std::fs::write(d.marker(), "").unwrap();
    d.abandon().await.unwrap_err();
    assert!(d.marker().exists());
}

struct Live(PathBuf);

#[async_trait::async_trait]
impl ProjectStores for Live {
    async fn open(&self, _project: &str) -> Result<Option<Arc<ObjectStore>>> {
        Ok(Some(Arc::new(ObjectStore::open(&self.0)?)))
    }
}

/// The drainer runs with the marker up, so what the restored index names is off its queue before
/// that index is live. Given up, the provider check queues it again.
#[tokio::test]
async fn slow_copies_leave_the_delete_queue_before_the_exchange() {
    for at in [Step::Kept, Step::MovedAside, Step::Exchanged] {
        let mut u = up().await;
        u.put_moved("cold", b"in the slow tier").await;
        u.put_sent(&["a"]).await;
        let copy = u.copy(CopySchedule::Nightly).await;
        let store = u.r.store.clone();
        let c = store.all_remote_ids().await.unwrap()[0].copies[0].clone();
        let gone = RemoteDeleteRequest {
            target: &c.target,
            object: &c.object_id,
            bytes: c.sealed_len,
            project_id: PROJECT,
            tenant_id: Some(TENANT),
        };
        let queued = u.r.control.enqueue_remote_deletes(&[gone], now_unix());
        assert_eq!(queued.unwrap(), 1);
        // The live store lets go of it too.
        store.delete_object("bkt", "cold").await.unwrap();
        for g in store.claim_remote_due(10).await.unwrap() {
            store.confirm_remote_deleted(&g.id, "use").await.unwrap();
        }
        assert!(store.all_remote_ids().await.unwrap().is_empty());
        drop(store);
        let d = u.stop();
        crash(&d, &copy, at).await;
        let pending = || d.control.remote_delete_pending("use").unwrap().0;
        assert_eq!(pending(), 0, "{at:?}");
        if at == Step::Exchanged {
            continue;
        }
        d.abandon().await.unwrap();
        for v in d.slow_s3.state().objects.values_mut().flatten() {
            v.last_modified -= ORPHAN_GRACE + 60;
        }
        let targets = slow_targets(&d.slow_s3, &d.work);
        let (stats, dir) = (SlowStats::default(), d.data.join("objectstore"));
        check(&d.control, &targets, &stats, &Live(d.live()), &dir)
            .await
            .unwrap();
        assert_eq!(pending(), 1, "{at:?}");
    }
}
