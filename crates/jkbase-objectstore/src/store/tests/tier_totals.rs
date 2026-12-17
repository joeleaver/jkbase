//! The running per-tier totals and the move queue always equal a full recount.

use super::*;

/// A tiny deterministic generator: the churn is random in shape but the same every run.
struct XorShift(u64);

impl XorShift {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// After every step of random churn — puts and overwrites in both classes, deletes,
/// multipart completes and aborts, moves, swaps a racing write defeats, releases and
/// deletes of moved objects — the totals kept in-transaction equal a recount.
#[tokio::test]
async fn running_totals_match_a_recount_after_churn() {
    let dir = root("tier-churn");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    s.create_bucket("ckt").await.unwrap();
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    let classes = [StorageClass::Standard, StorageClass::StandardIa];
    for step in 0..400 {
        let bucket = ["bkt", "ckt"][rng.below(2) as usize];
        let key = format!("k{}", rng.below(6));
        let class = classes[rng.below(2) as usize];
        let body = vec![b'x'; rng.below(40) as usize];
        match rng.below(7) {
            0 | 1 => put_class(&s, bucket, &key, &body, class).await,
            2 => s.delete_object(bucket, &key).await.unwrap(),
            3 => {
                let uid = s
                    .create_multipart_with(bucket, &key, "t", None, class)
                    .await
                    .unwrap();
                s.upload_part(bucket, &uid, 1, &body[..], None)
                    .await
                    .unwrap();
                if rng.below(4) == 0 {
                    s.abort_multipart(bucket, &uid).await.unwrap();
                } else {
                    s.complete_multipart(bucket, &key, &uid, &[1])
                        .await
                        .unwrap();
                }
            }
            4 | 5 => {
                let jobs = s.next_to_move(None, usize::MAX).await.unwrap();
                if !jobs.is_empty() {
                    let j = &jobs[rng.below(jobs.len() as u64) as usize];
                    let (b, k) = (j.bucket.clone(), j.key.clone());
                    if rng.below(3) == 0 {
                        // The customer's write lands between the copy and the swap.
                        let id = new_segment_id();
                        s.add_remote_pending(&id, 1, &copies_for(&id))
                            .await
                            .unwrap();
                        put_class(&s, &b, &k, b"y", class).await;
                        let ids: Vec<String> = j.segments.iter().map(|g| g.id.clone()).collect();
                        let out = s
                            .swap_to_remote(&b, &k, &ids, &[remote_ref(&id, 1, now_secs())])
                            .await
                            .unwrap();
                        assert_eq!(out, SwapOutcome::Changed);
                    } else {
                        assert_eq!(move_object(&s, &remote, &b, &k).await, SwapOutcome::Swapped);
                    }
                }
            }
            _ => {
                s.release_local_after(s.index_seq().await.unwrap())
                    .await
                    .unwrap();
            }
        }
        let d = s.inner.index.recount_tiers().unwrap();
        assert_eq!(s.tier_usage().await.unwrap(), d.totals, "step {step}");
        assert_eq!(s.inner.index.move_queue().unwrap(), d.queue, "step {step}");
        let live = s.inner.index.remote_live().unwrap();
        assert_eq!(live, d.remote_live, "step {step}");
    }
    // The churn reached every state the totals track.
    let t = s.tier_usage().await.unwrap();
    assert!(
        t.local_bytes > 0 && t.slow_bytes > 0 && t.slow_objects > 0,
        "{t:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An index written before the slow tier has no totals: the first open counts them once,
/// in one pass, and rebuilds the move queue and live remote ids; later opens trust the running values.
#[tokio::test]
async fn an_existing_index_is_recounted_once_on_open() {
    let dir = root("tier-recount");
    let remote = MemRemote::default();
    let s = ObjectStore::open(&dir).unwrap();
    s.create_bucket("bkt").await.unwrap();
    put_class(&s, "bkt", "a", b"local std", StorageClass::Standard).await;
    put_class(&s, "bkt", "q", b"queued", StorageClass::StandardIa).await;
    put_class(&s, "bkt", "m", b"moved!!", StorageClass::StandardIa).await;
    move_object(&s, &remote, "bkt", "m").await;
    let want = s.tier_usage().await.unwrap();
    let queue = s.inner.index.move_queue().unwrap();
    let live = s.inner.index.remote_live().unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(
        want,
        TierUsage {
            local_bytes: 15,
            slow_bytes: 7,
            slow_pending_bytes: 6,
            slow_objects: 2,
            slow_pending_objects: 1,
        }
    );
    s.inner.index.forget_tier_totals().unwrap();
    assert_eq!(s.tier_usage().await.unwrap(), TierUsage::default());
    assert!(s.inner.index.remote_live().unwrap().is_empty());
    drop(s);

    let s = ObjectStore::open(&dir).unwrap();
    assert_eq!(s.tier_usage().await.unwrap(), want);
    assert_eq!(s.inner.index.move_queue().unwrap(), queue);
    assert_eq!(s.inner.index.remote_live().unwrap(), live);
    assert_totals_exact(&s);
    let _ = std::fs::remove_dir_all(&dir);
}
