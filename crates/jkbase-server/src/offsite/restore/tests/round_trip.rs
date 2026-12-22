//! What a good copy gives back.

use super::*;
use crate::slow_remote::reader::RemoteSegments;
use jkbase_control::store::RemoteDeleteRequest;
use jkbase_objectstore::OpenOptions;

/// Restore `copy` over a store written to since, and compare byte for byte.
async fn gives_back(d: &Down, opener: &Opener, copy: &BackupCopy, want: &Contents) {
    let old = contents(&d.live()).await;
    assert_ne!(&old, want);
    let store = ObjectStore::open(d.live()).unwrap();
    let old_seq = store.index_seq().await.unwrap();
    drop(store);
    let r = d.restored(opener, copy).await;
    assert_eq!(r.objects, want.len() as u64);
    assert!(r.left_out.is_empty() && r.unreadable.is_empty());
    assert_eq!(&contents(&d.live()).await, want);
    // What was live is kept, whole.
    assert_eq!(contents(&r.replaced.unwrap()).await, old);
    assert!(!d.marker().exists());
    assert!(
        !d.data
            .join("objectstore-restore/staging")
            .join(PROJECT)
            .exists()
    );
    let store = ObjectStore::open(d.live()).unwrap();
    assert!(store.index_seq().await.unwrap() > old_seq + SEQ_MARGIN);
    // It takes writes.
    store
        .put_object("bkt", "after", &b"new"[..], "text/plain", None)
        .await
        .unwrap();
    drop(store);
    d.assert_named_total().await;
}

async fn written_since(u: &mut Up) {
    // Swaps no copy or confirmation has seen: only the live index knows.
    u.r.store.bump_seq_past(3 * SEQ_MARGIN).await.unwrap();
    u.r.store.delete_object("bkt", "a").await.unwrap();
    u.put_sent(&["b", "z"]).await;
    u.r.put("b", b"overwritten", StorageClass::Standard).await;
    u.r.round().await;
}

#[tokio::test]
async fn a_nightly_copy_comes_back_with_the_host_key() {
    let mut u = up().await;
    u.put_sent(&["a", "b", "c", "dir/d", "e"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    written_since(&mut u).await;
    let d = u.stop();
    gives_back(&d, &d.host(), &copy, &want).await;
}

#[tokio::test]
async fn a_nightly_copy_comes_back_with_the_recovery_key_alone() {
    let mut u = up().await;
    u.put_sent(&["a", "b", "c", "dir/d", "e"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    written_since(&mut u).await;
    let d = u.stop();
    gives_back(&d, &d.recovery(), &copy, &want).await;
}

/// Its record and index are in the hourly bucket, its parts in the nightly one.
#[tokio::test]
async fn an_hourly_copy_comes_back_with_the_recovery_key_alone() {
    let mut u = up().await;
    u.put_sent(&["a", "b", "c"]).await;
    u.copy(CopySchedule::Nightly).await;
    u.put_sent(&["d", "e"]).await;
    let copy = u.copy(CopySchedule::Hourly).await;
    let want = contents(&u.root()).await;
    assert_eq!(want.len(), 5);
    written_since(&mut u).await;
    let d = u.stop();
    gives_back(&d, &d.recovery(), &copy, &want).await;
}

#[tokio::test]
async fn an_empty_store_comes_back_empty() {
    let mut u = up().await;
    u.r.confirm_key();
    let copy = u.copy(CopySchedule::Nightly).await;
    u.put_sent(&["a"]).await;
    let d = u.stop();
    gives_back(&d, &d.recovery(), &copy, &Contents::new()).await;
}

/// The host lost the project's files altogether.
#[tokio::test]
async fn a_lost_store_comes_back() {
    let mut u = up().await;
    u.put_sent(&["a", "b"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let want = contents(&u.root()).await;
    let d = u.stop();
    std::fs::remove_dir_all(d.live()).unwrap();
    let r = d.restored(&d.host(), &copy).await;
    assert_eq!(r.replaced, None);
    assert_eq!(contents(&d.live()).await, want);
    d.assert_named_total().await;
}

/// Its data key went with the project: only the part lists hold its files' keys. An hourly copy
/// names some lists of the nightly bucket too.
#[tokio::test]
async fn a_deleted_projects_copies_come_back_to_its_owners_new_one() {
    let mut u = up().await;
    u.put_moved("cold", b"in the slow tier").await;
    u.put_sent(&["a", "b", "c", "d"]).await;
    let nightly = u.copy(CopySchedule::Nightly).await;
    let nightly_has = contents(&u.root()).await;
    u.put_sent(&["e"]).await;
    let hourly = u.copy(CopySchedule::Hourly).await;
    let hourly_has = contents(&u.root()).await;
    let d = u.stop();
    let shared = d.list_names(&d.hourly_s3, &hourly).await;
    assert!(shared.iter().any(|l| d.s3.state().objects.contains_key(l)));
    assert!(
        shared
            .iter()
            .any(|l| d.hourly_s3.state().objects.contains_key(l))
    );
    d.recreate(TENANT);
    for (copy, want) in [(&nightly, &nightly_has), (&hourly, &hourly_has)] {
        let r = d.restored(&d.recovery(), copy).await;
        assert_eq!(&contents(&d.live()).await, want);
        // Sealed under the lost key too: gone, and said so.
        assert_eq!(r.unreadable.len(), 1);
        assert_eq!(r.unreadable[0].key, "cold");
        let store = ObjectStore::open(d.live()).unwrap();
        assert!(store.head_object("bkt", "cold").await.is_err());
        // Nothing off-host is this project's yet: all of it is to be sent again.
        assert_eq!(store.backup_named().await.unwrap(), (0, 0));
        assert!(store.all_remote_ids().await.unwrap().is_empty());
        let queued = store.next_backup_batch(100).await.unwrap();
        assert_eq!(queued.len(), want.len());
        drop(store);
        d.assert_named_total().await;
    }
}

#[tokio::test]
async fn slow_objects_come_back_by_their_remote_copies_and_missing_ones_are_named() {
    let mut u = up().await;
    u.put_moved("cold", b"in the slow tier").await;
    let held: Vec<String> = u.slow_s3.state().objects.keys().cloned().collect();
    u.put_moved("gone", b"soon lost").await;
    u.put_sent(&["a"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let store = u.r.store.clone();
    let cold = store.all_remote_ids().await.unwrap();
    drop(store);
    // The project let go of both since, and the drainer hasn't deleted them yet.
    let deletes: Vec<RemoteDeleteRequest<'_>> = cold
        .iter()
        .flat_map(|r| &r.copies)
        .map(|c| RemoteDeleteRequest {
            target: &c.target,
            object: &c.object_id,
            bytes: c.sealed_len,
            project_id: PROJECT,
            tenant_id: Some(TENANT),
        })
        .collect();
    let queued = u.r.control.enqueue_remote_deletes(&deletes, now_unix());
    assert_eq!(queued.unwrap(), 2);
    let d = u.stop();
    d.slow_s3.state().objects.retain(|k, _| held.contains(k));
    let r = d.restored(&d.host(), &copy).await;
    assert_eq!(r.objects, 3);
    let missing: Vec<_> = r.slow.missing.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(missing, ["gone"]);
    assert!(r.slow.unchecked.is_empty());
    assert_eq!(d.control.remote_delete_pending("use").unwrap().0, 0);
    let reader = RemoteSegments::new(
        PROJECT.into(),
        d.control.clone(),
        d.keys.clone(),
        Arc::new(slow_targets(&d.slow_s3, &d.work)),
        Default::default(),
        None,
    );
    let opts = OpenOptions {
        remote_reader: Some(Arc::new(reader)),
        on_remote_retired: None,
    };
    let store = ObjectStore::open_with(d.live(), opts).unwrap();
    let (m, body) = store.get_object("bkt", "cold").await.unwrap();
    let got: Vec<_> = body
        .open(0, m.size)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(got.concat(), b"in the slow tier");
}

#[tokio::test]
async fn slow_copies_nobody_can_ask_about_are_named_and_stop_nothing() {
    let mut u = up().await;
    u.put_moved("cold", b"in the slow tier").await;
    u.put_sent(&["a"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    let d = u.stop();
    d.slow_s3.state().refuse_gets = true;
    let r = d.restored(&d.host(), &copy).await;
    assert_eq!(r.slow.unchecked[0].key, "cold");
    assert!(r.slow.missing.is_empty() && r.slow.unchecked_why.is_some());
    let nightly = d.s3.client();
    let from = Sources {
        nightly: &nightly,
        hourly: None,
        slow: None,
    };
    let r = restore(&d.control, &d.data, from, &d.host(), request(&copy)).await;
    let Outcome::Restored(r) = r.unwrap() else {
        panic!("not restored");
    };
    assert_eq!(r.slow.unchecked[0].key, "cold");
}

/// Files the replaced index alone knew of are still locked at the provider, so still metered.
#[tokio::test]
async fn files_only_the_replaced_store_named_go_to_the_tail() {
    let mut u = up().await;
    u.put_sent(&["a"]).await;
    let copy = u.copy(CopySchedule::Nightly).await;
    u.put_sent(&["a-much-longer-key-written-later"]).await;
    let d = u.stop();
    let usage = || {
        let owner = jkbase_control::store::LedgerOwner::Tenant(TENANT);
        d.control.backup_usage(owner, now_unix()).unwrap()
    };
    let before = usage();
    d.restored(&d.host(), &copy).await;
    let after = usage();
    assert!(after.named.bytes < before.named.bytes);
    assert_eq!(after.used().bytes, before.used().bytes);
}
