//! Freeing local segments after a move (`slow_remote::release`): superseded swaps go without a
//! provider request; live ones only after every copy reads back whole.

use super::*;
use crate::slow_remote::drainer::drain_project;
use crate::slow_remote::release::VERIFY_WINDOW;

/// Moved, then overwritten (or deleted), and the drainer deleted the old copies at once: the
/// swap's local segments are no copy of anything live, so the release frees them without
/// asking the provider (which no longer has them). Nothing is reported missing, and the swap
/// is never offered again.
#[tokio::test]
async fn an_overwritten_or_deleted_object_releases_without_a_check() {
    for delete in [false, true] {
        let r = rig(
            if delete {
                "release-deleted"
            } else {
                "release-overwritten"
            },
            1,
        )
        .await;
        r.confirm_key();
        r.put_slow("k", b"first").await;
        assert_eq!(r.move_all().await.moved, 1);
        let seq = r.store.index_seq().await.unwrap();
        if delete {
            r.store.delete_object("bkt", "k").await.unwrap();
        } else {
            r.put_slow("k", b"second").await;
        }
        let d = drain_project(
            &r.control, &r.gates, &r.targets, &r.stats, &r.store, PROJECT,
        )
        .await
        .unwrap();
        assert_eq!(d.deleted, 1, "{d:?}");
        assert_eq!(r.provider_versions(), 0);
        // Any provider request would fail now: none may be made.
        r.s3[0].state().refuse_gets = true;
        let rep = r.release(Some(seq)).await.unwrap();
        assert_eq!(
            (rep.freed, rep.superseded, rep.restored, rep.unchecked),
            (1, 1, 0, 0),
            "{rep:?}"
        );
        assert_eq!(SlowStats::get(&r.stats.provider_missing), 0);
        let again = r.release(Some(seq)).await.unwrap();
        assert_eq!((again.freed, again.superseded), (0, 0), "{again:?}");
        if !delete {
            assert_eq!(r.read("k").await.unwrap(), b"second");
        }
    }
}

/// Damage that keeps the size (one flipped byte, in the first window or a later one) passes
/// the `HEAD` but not the read-back: the local segments stay, the object goes back on them,
/// and the bytes still read whole. An intact copy reads back and is freed.
#[tokio::test]
async fn damage_that_keeps_the_size_is_caught_before_release() {
    let data = bytes((VERIFY_WINDOW + 70_000) as usize);
    for at in [100, data.len() - 10] {
        let r = rig(&format!("release-damaged-{at}"), 1).await;
        r.confirm_key();
        r.put_slow("k", &data).await;
        assert_eq!(r.move_all().await.moved, 1);
        let seq = r.store.index_seq().await.unwrap();
        let (_, key, _) = r.live_copies().await.remove(0);
        {
            let mut st = r.s3[0].state();
            let v = &mut st.objects.get_mut(&key).unwrap()[0];
            let d = v.data.as_mut().unwrap();
            let len = d.len();
            d[at.min(len - 1)] ^= 1;
        }
        let rep = r.release(Some(seq)).await.unwrap();
        assert_eq!((rep.freed, rep.restored), (0, 1), "byte {at}: {rep:?}");
        assert_eq!(SlowStats::get(&r.stats.provider_missing), 1);
        assert_eq!(r.read("k").await.unwrap(), data, "read from local again");
        assert_eq!(r.store.next_to_move(None, 10).await.unwrap().len(), 1);

        // Moved afresh, intact: verified (every sealed byte read back once) and freed.
        assert_eq!(r.move_all().await.moved, 1);
        let seq = r.store.index_seq().await.unwrap();
        let before = SlowStats::get(&r.stats.verified_bytes);
        let rep = r.release(Some(seq)).await.unwrap();
        assert_eq!((rep.freed, rep.restored), (1, 0), "{rep:?}");
        let sealed = jkbase_seal::sealed_len(data.len() as u64).unwrap();
        let chunks = sealed - jkbase_seal::sealed_len(0).unwrap() + jkbase_seal::layout::TAG;
        assert_eq!(
            SlowStats::get(&r.stats.verified_bytes) - before,
            chunks,
            "every chunk read back exactly once"
        );
        assert_eq!(r.read("k").await.unwrap(), data);
    }
}

/// An empty object's one sealed chunk (a tag over nothing) is read back too: damaged, the
/// object stays local; intact, it is freed.
#[tokio::test]
async fn an_empty_object_is_verified() {
    let r = rig("release-empty", 1).await;
    r.confirm_key();
    r.put_slow("k", b"").await;
    assert_eq!(r.move_all().await.moved, 1);
    let seq = r.store.index_seq().await.unwrap();
    let (_, key, _) = r.live_copies().await.remove(0);
    {
        let mut st = r.s3[0].state();
        let d = st.objects.get_mut(&key).unwrap()[0].data.as_mut().unwrap();
        let last = d.len() - 1;
        d[last] ^= 1;
    }
    let rep = r.release(Some(seq)).await.unwrap();
    assert_eq!((rep.freed, rep.restored), (0, 1), "{rep:?}");
    assert_eq!(r.move_all().await.moved, 1);
    let seq = r.store.index_seq().await.unwrap();
    let rep = r.release(Some(seq)).await.unwrap();
    assert_eq!((rep.freed, rep.restored), (1, 0), "{rep:?}");
    assert_eq!(
        SlowStats::get(&r.stats.verified_bytes),
        2 * jkbase_seal::layout::TAG
    );
    assert_eq!(r.read("k").await.unwrap(), b"");
}
