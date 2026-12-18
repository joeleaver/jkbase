use super::*;
use crate::slow_remote::mover::release_confirmed;
use crate::slow_remote::now_secs;
use crate::slow_remote::provider_check::{KnownStore, ORPHAN_GRACE, check};

async fn known(r: &Rig) -> Vec<KnownStore> {
    let root = r.dir.join("objectstore").join(PROJECT);
    vec![KnownStore {
        project_id: PROJECT.into(),
        store: Arc::new(ObjectStore::open(&root).unwrap()),
    }]
}

/// Unknown and old: queued for deletion. Unknown and young, or not our pattern: left.
/// Everything the index names: untouched.
#[tokio::test]
async fn only_old_unknown_objects_are_queued() {
    let r = rig("check-orphans", 2).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    let old = jkbase_seal::ObjectId::random().to_hex();
    let young = jkbase_seal::ObjectId::random().to_hex();
    {
        let mut st = r.s3[0].state();
        let long_ago = now_secs() - ORPHAN_GRACE - 60;
        st.put(&format!("seg/{old}"), vec![0; 9], long_ago);
        st.put(&format!("seg/{young}"), vec![0; 9], now_secs());
        st.put("seg/not-ours", vec![0; 9], long_ago);
    }
    let rep = check(&r.control, &r.targets, &r.stats, &known(&r).await)
        .await
        .unwrap();
    assert_eq!(
        (
            rep.orphans_queued,
            rep.orphans_young,
            rep.foreign,
            rep.missing
        ),
        (1, 1, 1, 0),
        "{rep:?}"
    );
    assert_eq!(r.control.remote_delete_pending("use").unwrap().0, 1);
    assert_eq!(r.control.remote_delete_pending("usw").unwrap().0, 0);
    let claimed = r
        .control
        .claim_remote_deletes("use", now_secs() + 1, 10, 60)
        .unwrap();
    assert_eq!(claimed[0].object, old);
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    assert_eq!(r.provider_versions(), 5, "the check deletes nothing itself");
}

/// A live copy the provider lacks: reported and counted. While the local segment still
/// waits, the object goes back to it; once released, the index row stays as it is.
#[tokio::test]
async fn a_missing_live_copy_is_reported_and_never_deletes_index_rows() {
    let r = rig("check-missing", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    let (_, key, _) = r.live_copies().await.remove(0);
    let saved = r.s3[0].state().objects.remove(&key).unwrap();
    let rep = check(&r.control, &r.targets, &r.stats, &known(&r).await)
        .await
        .unwrap();
    assert_eq!((rep.missing, rep.restored), (1, 1), "{rep:?}");
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);

    // Moved again and released: a loss now can only be reported.
    r.move_all().await;
    let seq = r.store.index_seq().await.unwrap();
    let rel = release_confirmed(&r.store, &r.targets, &r.stats, Some(seq))
        .await
        .unwrap();
    assert_eq!(rel.freed, 1);
    let live = r.live_copies().await;
    let (_, key, _) = live[0].clone();
    r.s3[0].state().objects.remove(&key).unwrap();
    let rep = check(&r.control, &r.targets, &r.stats, &known(&r).await)
        .await
        .unwrap();
    assert_eq!((rep.missing, rep.restored), (1, 0), "{rep:?}");
    assert_eq!(r.live_copies().await, live, "index rows untouched");
    assert_eq!(SlowStats::get(&r.stats.provider_missing), 2);
    drop(saved);
}
