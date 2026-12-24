//! Freeing local segments after a move (`slow_remote::release`): superseded swaps go without a
//! provider request; live ones only after every copy reads back whole.

use super::*;
use crate::slow_remote::drainer::drain_project;
use crate::slow_remote::release::{MAX_ATTEMPTS, RETRY_FIRST, RETRY_MAX, VERIFY_WINDOW};
use std::time::Duration;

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

/// A provider that keeps failing the read-back: the swap backs off (no request while it
/// waits, the wait doubling), and after [`MAX_ATTEMPTS`] failures it is given up loudly and
/// never read again, the object still local. The swap behind it is not starved meanwhile.
#[tokio::test]
async fn a_failing_check_backs_off_and_is_given_up() {
    let r = rig("release-backoff", 1).await;
    r.confirm_key();
    let data = bytes(10_000);
    r.put_slow("k", &data).await;
    assert_eq!(r.move_all().await.moved, 1);
    let seq = r.store.index_seq().await.unwrap();
    r.s3[0].state().refuse_gets = true;
    let gets = || r.s3[0].state().gets;
    let mut now = 1_000_000;
    let mut wait = RETRY_FIRST;
    for attempt in 1..=MAX_ATTEMPTS {
        let before = gets();
        let rep = r.release_at(Some(seq), now).await.unwrap();
        assert_eq!(
            (rep.freed, rep.unchecked),
            (0, 1),
            "attempt {attempt}: {rep:?}"
        );
        assert!(gets() > before, "attempt {attempt} asked the provider");
        assert_eq!(rep.given_up, usize::from(attempt == MAX_ATTEMPTS));
        // Held until the wait is over: no provider request.
        let before = gets();
        let held = r.release_at(Some(seq), now + wait - 1).await.unwrap();
        assert_eq!((held.held, held.unchecked), (1, 0), "{held:?}");
        assert_eq!(gets(), before, "no request while backing off");
        now += wait;
        wait = (wait * 2).min(RETRY_MAX);
    }
    assert_eq!(SlowStats::get(&r.stats.release_stuck), 1);
    // Given up: never read again, however long it waits; the provider recovering changes
    // nothing until a restart (a fresh backoff) retries it.
    r.s3[0].state().refuse_gets = false;
    let before = gets();
    let rep = r.release_at(Some(seq), now + 10 * RETRY_MAX).await.unwrap();
    assert_eq!((rep.freed, rep.held), (0, 1), "{rep:?}");
    assert_eq!(gets(), before);
    assert_eq!(r.read("k").await.unwrap(), data, "still readable");
    *r.retries.lock().await = Default::default();
    let rep = r.release_at(Some(seq), now).await.unwrap();
    assert_eq!(rep.freed, 1, "a fresh process frees it: {rep:?}");
}

/// Shutdown stops a release at a swap boundary: the checks in flight are dropped, the swaps
/// already checked are freed, and the call returns without waiting for the rest. The rest stay
/// awaiting release, for the next call.
#[tokio::test]
async fn a_stop_ends_a_release_at_a_swap_boundary() {
    let r = rig("release-stop", 1).await;
    r.confirm_key();
    const N: usize = 20;
    /// Swaps the release checks at once.
    const IN_FLIGHT: usize = 8;
    for i in 0..N {
        r.put_slow(&format!("k{i:02}"), b"bytes").await;
    }
    assert_eq!(r.move_all().await.moved, N as u64);
    let seq = r.store.index_seq().await.unwrap();
    // A check is a HEAD and one ranged GET. Only so many requests are answered: the first
    // checks finish, and then every one in flight waits on a GET that is never answered.
    let answered = {
        let mut s = r.s3[0].state();
        s.hang_gets_past = Some(s.gets + N);
        s.range_gets
    };
    let release = r.release(Some(seq));
    tokio::pin!(release);
    let all_in_flight_hang = async {
        while r.s3[0].state().hung_gets < IN_FLIGHT {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        rep = &mut release => panic!("ended before the stop: {rep:?}"),
        r = tokio::time::timeout(Duration::from_secs(60), all_in_flight_hang) => {
            r.expect("the checks in flight never all hung");
        }
    }
    let checked = r.s3[0].state().range_gets - answered;
    r.stop.cancel();
    // A call that waited for a check in flight would never return.
    let rep = tokio::time::timeout(Duration::from_secs(5), release)
        .await
        .expect("waited for the checks in flight after the stop")
        .unwrap();
    assert!(rep.stopped, "{rep:?}");
    assert!(checked > 0 && checked < N, "{checked} checked");
    assert_eq!(rep.freed, checked, "{rep:?}");
    let (left, _) = r.store.awaiting_release().await.unwrap();
    assert_eq!(
        left as usize,
        N - rep.freed,
        "the rest wait for the next call"
    );
    r.s3[0].state().hang_gets_past = None;
    for i in 0..N {
        assert_eq!(r.read(&format!("k{i:02}")).await.unwrap(), b"bytes");
    }
}
