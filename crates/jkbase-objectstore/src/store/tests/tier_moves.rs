//! The mover's swap: never undoes a customer's write, never loses a remote id to a crash,
//! and frees the local copy only after a backup that includes the move.

use super::*;

/// A swap keeps the object's size, etag and last-modified, leaves the move queue, and
/// holds the local segment — readable, and NOT garbage — until a backup taken after the
/// swap.
#[tokio::test]
async fn swap_holds_local_bytes_until_a_later_backup() {
    let dir = root("tier-swap");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"0123456789", StorageClass::StandardIa).await;
    let before = s.head_object("bkt", "k").await.unwrap();
    let local_seg = row(&s, "bkt", "k").segments[0].id.clone();
    let before_swap = s.index_seq().await.unwrap();
    assert_eq!(
        move_object(&s, &remote, "bkt", "k").await,
        SwapOutcome::Swapped
    );

    assert_eq!(s.head_object("bkt", "k").await.unwrap(), before);
    assert!(row(&s, "bkt", "k").segments[0].remote.is_some());
    assert!(s.next_to_move(None, 10).await.unwrap().is_empty());
    assert_eq!(
        s.tier_usage().await.unwrap(),
        TierUsage {
            slow_bytes: 10,
            slow_objects: 1,
            ..TierUsage::default()
        }
    );
    assert_eq!(
        s.inner.index.awaiting_backup().unwrap(),
        std::slice::from_ref(&local_seg)
    );
    assert!(due(&s).is_empty(), "awaiting a backup is not garbage");
    assert!(local(&dir).exists(&local_seg));

    assert_eq!(s.release_local_after(before_swap).await.unwrap(), 0);
    assert_eq!(
        s.inner.index.awaiting_backup().unwrap(),
        std::slice::from_ref(&local_seg)
    );
    let after_swap = s.index_seq().await.unwrap();
    assert_eq!(after_swap, before_swap + 1);
    assert_eq!(s.release_local_after(after_swap).await.unwrap(), 1);
    assert!(!local(&dir).exists(&local_seg));
    assert!(s.inner.index.awaiting_backup().unwrap().is_empty());
    assert_totals_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Release follows the index's swap order, never a clock: a swap made with the clock
/// stepped far back (or forward) is held by every backup sequence number read before it,
/// and freed by the first read after it.
#[tokio::test]
async fn a_clock_step_cannot_free_a_segment_a_backup_needs() {
    let dir = root("tier-swap-seq");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    let ix = &s.inner.index;
    let mut segs = Vec::new();
    // A first swap at a sane time, then one with the clock stepped back to 1970.
    for (key, now) in [("a", 1_000_000u64), ("b", 1)] {
        put_class(&s, "bkt", key, b"x", StorageClass::StandardIa).await;
        let seg = row(&s, "bkt", key).segments[0].clone();
        let id = new_segment_id();
        ix.add_remote_pending(&id, 1, &copies_for(&id), now)
            .unwrap();
        let before = ix.index_seq().unwrap();
        let outcome = ix
            .swap_to_remote(
                "bkt",
                key,
                std::slice::from_ref(&seg.id),
                &[remote_ref(&id, 1, now)],
                now,
            )
            .unwrap();
        assert_eq!(outcome, SwapOutcome::Swapped);
        assert_eq!(ix.index_seq().unwrap(), before + 1);
        segs.push((before, seg.id));
    }
    let [(seq_a, seg_a), (seq_b, seg_b)] = <[_; 2]>::try_from(segs).unwrap();
    // A backup read before swap "a" frees nothing, however old swap "b"'s clock says it is.
    assert!(
        ix.release_local_after(seq_a, u64::MAX)
            .unwrap()
            .local
            .is_empty()
    );
    // One read between the swaps frees "a" only.
    assert_eq!(ix.release_local_after(seq_b, 2).unwrap().local, [seg_a]);
    assert_eq!(ix.awaiting_backup().unwrap(), std::slice::from_ref(&seg_b));
    assert_eq!(ix.release_local_after(seq_b + 1, 2).unwrap().local, [seg_b]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A customer's overwrite (or delete) between the mover's copy and its swap wins: the
/// swap reports `Changed`, the new object stays as written, and the copies the mover made
/// are remote garbage — the id is never lost.
#[tokio::test]
async fn a_racing_overwrite_wins_over_the_swap() {
    let dir = root("tier-race");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    for (key, overwrite) in [("over", true), ("gone", false)] {
        put_class(&s, "bkt", key, b"old", StorageClass::StandardIa).await;
        let job = s
            .next_to_move(None, 10)
            .await
            .unwrap()
            .into_iter()
            .find(|j| j.key == key)
            .unwrap();
        let id = new_segment_id();
        s.add_remote_pending(&id, 3, &copies_for(&id))
            .await
            .unwrap();
        if overwrite {
            put_class(&s, "bkt", key, b"new!", StorageClass::StandardIa).await;
        } else {
            s.delete_object("bkt", key).await.unwrap();
        }
        let expected: Vec<String> = job.segments.iter().map(|g| g.id.clone()).collect();
        let outcome = s
            .swap_to_remote("bkt", key, &expected, &[remote_ref(&id, 3, now_secs())])
            .await
            .unwrap();
        assert_eq!(outcome, SwapOutcome::Changed, "{key}");
        let garbage = s.claim_remote_due(10).await.unwrap();
        assert!(
            garbage
                .iter()
                .any(|g| g.id == id && g.copies == copies_for(&id))
        );
    }
    assert_eq!(
        read_all(s.get_object("bkt", "over").await.unwrap().1).await,
        b"new!"
    );
    // The overwrite is itself queued, with its own segments.
    let jobs = s.next_to_move(None, 10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].segments, row(&s, "bkt", "over").segments);
    assert_totals_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A malformed swap changes nothing: refs that aren't remote, hold a different number of
/// bytes, don't match their pending record, or were never recorded pending.
#[tokio::test]
async fn malformed_swaps_are_refused_whole() {
    let dir = root("tier-bad-swap");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"12345", StorageClass::StandardIa).await;
    let expected = vec![row(&s, "bkt", "k").segments[0].id.clone()];
    let id = new_segment_id();
    s.add_remote_pending(&id, 5, &copies_for(&id))
        .await
        .unwrap();
    let mut wrong_copies = remote_ref(&id, 5, 1);
    wrong_copies.remote.as_mut().unwrap().copies.pop();
    let unrecorded = new_segment_id();
    let bad: [Vec<SegRef>; 5] = [
        vec![],
        vec![SegRef::local(id.clone(), 5)],
        vec![remote_ref(&id, 4, 1)],
        vec![wrong_copies],
        vec![remote_ref(&unrecorded, 5, 1)],
    ];
    for refs in bad {
        assert!(
            s.swap_to_remote("bkt", "k", &expected, &refs)
                .await
                .is_err(),
            "{refs:?}"
        );
        assert!(row(&s, "bkt", "k").segments[0].remote.is_none());
        assert_eq!(s.next_to_move(None, 10).await.unwrap().len(), 1);
    }
    // The pending record survived every refusal, so the well-formed swap still lands.
    let ok = s
        .swap_to_remote("bkt", "k", &expected, &[remote_ref(&id, 5, 1)])
        .await
        .unwrap();
    assert_eq!(ok, SwapOutcome::Swapped);
    // Ids are validated before they're recorded, and never reused.
    assert!(
        s.add_remote_pending("../x", 1, &copies_for("x"))
            .await
            .is_err()
    );
    let fresh = new_segment_id();
    s.add_remote_pending(&fresh, 1, &copies_for(&fresh))
        .await
        .unwrap();
    assert!(
        s.add_remote_pending(&fresh, 1, &copies_for(&fresh))
            .await
            .is_err()
    );
    let fresh = new_segment_id();
    let mut twice = copies_for(&fresh);
    twice[1].target = twice[0].target.clone();
    assert!(s.add_remote_pending(&fresh, 1, &twice).await.is_err());
    assert!(s.add_remote_pending(&fresh, 1, &[]).await.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A mover that died after recording its copies pending (and maybe writing them) leaves
/// a row the sweep turns into remote garbage once past the orphan age — counted from
/// when its write began — and never before; a swap of a swept id is refused.
#[tokio::test]
async fn a_crashed_move_is_swept_to_remote_garbage() {
    let dir = root("tier-crash");
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "k", b"abc", StorageClass::StandardIa).await;
    let expected = vec![row(&s, "bkt", "k").segments[0].id.clone()];
    let now = now_secs();
    let (fresh, dead) = (new_segment_id(), new_segment_id());
    let ix = &s.inner.index;
    let born = now - crate::index::PENDING_ORPHAN_AGE - 1;
    ix.add_remote_pending(&fresh, 3, &copies_for(&fresh), now)
        .unwrap();
    ix.add_remote_pending(&dead, 3, &copies_for(&dead), born)
        .unwrap();
    let due_now = s.claim_remote_due(10).await.unwrap();
    assert_eq!(due_now.len(), 1);
    assert_eq!(
        (due_now[0].id.as_str(), due_now[0].written),
        (dead.as_str(), born)
    );
    assert_eq!(
        ix.remote_garbage_ids().unwrap(),
        std::slice::from_ref(&dead)
    );
    assert!(
        s.swap_to_remote("bkt", "k", &expected, &[remote_ref(&dead, 3, born)])
            .await
            .is_err()
    );
    // The mover's own give-up path does the same at once.
    assert!(s.discard_remote_pending(&fresh).await.unwrap());
    assert!(!s.discard_remote_pending(&fresh).await.unwrap());
    assert_eq!(s.claim_remote_due(10).await.unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}
