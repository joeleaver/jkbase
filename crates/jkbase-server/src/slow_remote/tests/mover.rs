use super::*;
use crate::slow_remote::drainer::drain_project;
use crate::slow_remote::mover::Skipped;
use jkbase_control::store::DataKeyState;
use jkbase_objectstore::RemoteState;
use std::time::Duration;

/// No confirmed key, no move: a missing key is minted (pending) and the pass skipped; a
/// pending one is skipped again. Nothing reaches a provider.
#[tokio::test]
async fn a_pending_key_moves_nothing() {
    let r = rig("pending-key", 2).await;
    r.put_slow("k", b"hello").await;
    for _ in 0..2 {
        let rep = r.move_all().await;
        assert_eq!(rep.skipped, Some(Skipped::KeyNotConfirmed));
        assert_eq!(rep.moved, 0);
    }
    let generation = r.control.project_generation(PROJECT).unwrap().unwrap();
    assert!(matches!(
        r.control
            .project_data_key(PROJECT, &generation, &r.keys.host_key)
            .unwrap(),
        DataKeyState::Pending { .. }
    ));
    assert_eq!(r.provider_versions(), 0);
    assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);
    let none = move_project(r.ctx(), &r.store, PROJECT, None, None)
        .await
        .unwrap();
    assert_eq!(none.skipped, Some(Skipped::NoKeys));
}

/// Seal, one STANDARD_IA copy per target under its own random name, swap, and read back
/// whole and by range. The two providers hold unrelated ciphertext; the work dir is empty.
#[tokio::test]
async fn a_move_puts_two_sealed_copies_and_reads_decrypt() {
    let r = rig("move-read", 2).await;
    r.confirm_key();
    let data = bytes(2 * 1024 * 1024 + 70_001);
    r.put_slow("k", &data).await;
    let rep = r.move_all().await;
    assert_eq!((rep.moved, rep.failed, rep.changed), (1, 0, 0), "{rep:?}");
    assert!(r.store.next_to_move(None, 10).await.unwrap().is_empty());

    let copies = r.live_copies().await;
    assert_eq!(copies.len(), 2);
    assert_ne!(copies[0].1, copies[1].1, "each copy has its own name");
    let mut sealed = Vec::new();
    for (i, key, version) in &copies {
        let mut st = r.s3[*i].state();
        let v = st.only_version(key);
        assert_eq!(&v.id, version);
        assert_eq!(v.class, "STANDARD_IA");
        let d = v.data.clone().unwrap();
        assert!(!d.windows(64).any(|w| w == &data[..64]), "ciphertext only");
        sealed.push(d);
    }
    assert_ne!(sealed[0], sealed[1]);
    assert_eq!(std::fs::read_dir(r.targets.work_dir()).unwrap().count(), 0);

    assert_eq!(r.read("k").await.unwrap(), data);
    for (start, len) in [
        (0, 1),
        (65_535, 2),
        (1_048_570, 20),
        (2 * 1024 * 1024, 70_001),
    ] {
        let got = r.read_range("k", start, len).await.unwrap();
        assert_eq!(
            got,
            &data[start as usize..(start + len) as usize],
            "{start}+{len}"
        );
    }
    assert!(SlowStats::get(&r.stats.fetched_bytes) > data.len() as u64);
}

/// A customer's overwrite while a copy is uploading: the swap is refused, the copies become
/// garbage, the drainer deletes them, and the new bytes stay readable locally.
#[tokio::test]
async fn an_overwrite_during_the_move_discards_its_copies() {
    let r = rig("move-changed", 2).await;
    r.confirm_key();
    r.put_slow("k", b"old bytes").await;
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    r.s3[1].state().hold_put = Some((arrived.clone(), release.clone()));
    let (rep, ()) = tokio::join!(r.move_all(), async {
        arrived.notified().await;
        r.put_slow("k", b"new bytes").await;
        release.notify_one();
    });
    assert_eq!((rep.moved, rep.changed), (0, 1), "{rep:?}");
    assert_eq!(r.read("k").await.unwrap(), b"new bytes");
    let garbage = r.store.all_remote_ids().await.unwrap();
    assert!(
        garbage.iter().all(|g| g.state == RemoteState::Garbage),
        "{garbage:?}"
    );
    assert_eq!(r.provider_versions(), 2);
    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!(d.deleted, 1, "{d:?}");
    assert_eq!(r.provider_versions(), 0);
    assert!(r.store.all_remote_ids().await.unwrap().is_empty());
    // Still queued: the new bytes move next pass.
    assert_eq!(r.move_all().await.moved, 1);
}

/// One target refusing: no swap, the copy that did land is garbage, the object stays local
/// and queued, and the drainer deletes the landed copy (and the never-written one by name).
#[tokio::test]
async fn a_failed_copy_leaves_the_object_local_and_its_copies_garbage() {
    let r = rig("move-fail", 2).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.s3[1].state().refuse_puts = true;
    let rep = r.move_all().await;
    assert_eq!((rep.moved, rep.failed), (0, 1), "{rep:?}");
    assert_eq!(SlowStats::get(&r.stats.move_failures), 1);
    assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    assert_eq!(r.s3[0].state().versions(), 1);
    let d = drain_project(
        &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
    )
    .await
    .unwrap();
    assert_eq!(d.deleted, 1, "{d:?}");
    assert_eq!(r.provider_versions(), 0);
    assert_eq!(std::fs::read_dir(r.targets.work_dir()).unwrap().count(), 0);
}

/// A project a delete is draining isn't moved, and a delete arriving mid-pass stops it.
#[tokio::test]
async fn a_draining_delete_stops_the_mover() {
    let r = rig("move-drain", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    let held = r
        .gates
        .drain(PROJECT, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(r.move_all().await.skipped, Some(Skipped::Deleting));
    drop(held);
    assert_eq!(r.provider_versions(), 0);
}

/// The server stopping mid-move: the pass ends at once, the object stays local and queued,
/// nothing counts as a failure, and the move's pending row is already garbage for the drainer
/// (not left for the sweep's 12 h). A pass started after the stop moves nothing.
#[tokio::test]
async fn a_shutdown_stops_the_mover_and_discards_its_copies() {
    let r = rig("move-stop", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    let (arrived, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    r.s3[0].state().hold_put = Some((arrived.clone(), release.clone()));
    let (rep, ()) = tokio::join!(r.move_all(), async {
        arrived.notified().await;
        r.stop.cancel();
    });
    release.notify_one();
    assert!(rep.interrupted, "{rep:?}");
    assert_eq!((rep.moved, rep.failed), (0, 0), "{rep:?}");
    assert_eq!(SlowStats::get(&r.stats.move_failures), 0);
    let held = r.store.all_remote_ids().await.unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].state, RemoteState::Garbage, "{held:?}");
    assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    let again = r.move_all().await;
    assert!(again.interrupted && again.moved == 0, "{again:?}");
}

/// `None` (no confirmed backup) frees nothing; a confirmed backup frees the local segment
/// only after its copy answered HEAD with the right size.
#[tokio::test]
async fn release_needs_a_confirmed_backup_and_a_present_copy() {
    let r = rig("release", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    let seq = r.store.index_seq().await.unwrap();
    let none = r.release(None).await.unwrap();
    assert_eq!(none.freed, 0);
    let early = r.release(Some(seq - 1)).await.unwrap();
    assert_eq!(early.freed, 0);
    let rep = r.release(Some(seq)).await.unwrap();
    assert_eq!(
        (rep.freed, rep.unchecked, rep.restored),
        (1, 0, 0),
        "{rep:?}"
    );
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
}

/// With one copy: a copy gone before release puts the object back on its local segment and
/// queues it again; a provider that refuses the check keeps the local segment for later.
#[tokio::test]
async fn a_missing_copy_before_release_keeps_the_object_local() {
    let r = rig("release-missing", 1).await;
    r.confirm_key();
    r.put_slow("k", b"bytes").await;
    r.move_all().await;
    let seq = r.store.index_seq().await.unwrap();
    let (_, key, _) = r.live_copies().await.remove(0);

    // A refusal is "don't know", not "gone": kept, nothing restored.
    r.s3[0].state().refuse_gets = true;
    let rep = r.release(Some(seq)).await.unwrap();
    assert_eq!(
        (rep.freed, rep.unchecked, rep.restored),
        (0, 1, 0),
        "{rep:?}"
    );
    r.s3[0].state().refuse_gets = false;

    r.s3[0].state().objects.get_mut(&key).unwrap()[0].data = Some(b"short".to_vec());
    // Checked again once the refusal's backoff is over.
    let later = crate::slow_remote::now_secs() + crate::slow_remote::release::RETRY_FIRST;
    let rep = r.release_at(Some(seq), later).await.unwrap();
    assert_eq!(
        (rep.freed, rep.restored),
        (0, 1),
        "wrong size is a lost copy: {rep:?}"
    );
    assert_eq!(SlowStats::get(&r.stats.provider_missing), 1);
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
    assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);

    // Moved again; this time the provider is gone entirely.
    assert_eq!(r.move_all().await.moved, 1);
    let seq = r.store.index_seq().await.unwrap();
    r.s3[0].state().objects.clear();
    let rep = r.release(Some(seq)).await.unwrap();
    assert_eq!((rep.freed, rep.restored), (0, 1), "{rep:?}");
    assert_eq!(r.read("k").await.unwrap(), b"bytes");
}
