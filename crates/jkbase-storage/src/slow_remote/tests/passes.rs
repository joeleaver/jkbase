//! A mover pass is bounded, resumes where the last one stopped, and rounds rotate.

use super::*;
use crate::slow_remote::mover::{Cursor, PassLimits, Rotation};

async fn pass(r: &Rig, limits: PassLimits, from: Option<&Cursor>) -> MoveReport {
    let ctx = MoverCtx { limits, ..r.ctx() };
    move_project(ctx, &r.store, PROJECT, Some(r.keys()), from)
        .await
        .unwrap()
}

fn objects(n: u64) -> PassLimits {
    PassLimits {
        objects: n,
        ..PassLimits::default()
    }
}

fn at(key: &str) -> Cursor {
    ("bkt".to_string(), key.to_string())
}

/// A pass stops at its object bound and says where; the next starts after it, a key written
/// behind the cursor meanwhile is reached by wrapping once to the front, and a pass that got
/// round the whole queue resumes from the front.
#[tokio::test]
async fn a_pass_stops_at_its_bound_and_the_next_resumes_after_it() {
    let r = rig("pass-bound", 1).await;
    r.confirm_key();
    for k in ["k1", "k2", "k3", "k4", "k5"] {
        r.put_slow(k, b"bytes").await;
    }
    let first = pass(&r, objects(2), None).await;
    assert_eq!(
        (first.moved, first.resume.clone()),
        (2, Some(at("k2"))),
        "{first:?}"
    );
    // A tenant writing new keys meanwhile: one after the cursor, one before it.
    r.put_slow("k9", b"bytes").await;
    r.put_slow("a0", b"bytes").await;
    let second = pass(&r, objects(2), first.resume.as_ref()).await;
    assert_eq!(
        (second.moved, second.resume.clone()),
        (2, Some(at("k4"))),
        "{second:?}"
    );
    let third = pass(&r, objects(10), second.resume.as_ref()).await;
    assert_eq!(
        (third.moved, third.resume.clone()),
        (3, None),
        "k5, k9, then a0: {third:?}"
    );
    assert!(r.store.next_to_move(None, 10).await.unwrap().is_empty());
}

/// The byte and wall-time bounds stop a pass the same way; a pass that can't start keeps the
/// cursor it was given.
#[tokio::test]
async fn bytes_and_time_bound_a_pass_too() {
    let r = rig("pass-bytes", 1).await;
    r.confirm_key();
    for k in ["k1", "k2", "k3"] {
        r.put_slow(k, b"0123456789").await;
    }
    let by_bytes = PassLimits {
        bytes: 15,
        ..PassLimits::default()
    };
    let rep = pass(&r, by_bytes, None).await;
    assert_eq!(
        (rep.moved, rep.resume.clone()),
        (2, Some(at("k2"))),
        "{rep:?}"
    );
    let no_time = PassLimits {
        wall: std::time::Duration::ZERO,
        ..PassLimits::default()
    };
    let rep = pass(&r, no_time, Some(&at("k2"))).await;
    assert_eq!(
        (rep.moved, rep.resume.clone()),
        (0, Some(at("k2"))),
        "{rep:?}"
    );
    let rep = pass(&r, PassLimits::default(), rep.resume.as_ref()).await;
    assert_eq!((rep.moved, rep.resume), (1, None));
}

/// A failing object at the front of the queue can't hold back the ones behind it: the next
/// pass resumes after it instead of retrying it first.
#[tokio::test]
async fn failures_at_the_front_dont_starve_the_rest() {
    let r = rig("pass-fail-front", 1).await;
    r.confirm_key();
    r.put_slow("a", b"bytes").await;
    r.put_slow("b", b"bytes").await;
    r.s3[0].state().refuse_puts = true;
    let rep = pass(&r, objects(1), None).await;
    assert_eq!(
        (rep.failed, rep.resume.clone()),
        (1, Some(at("a"))),
        "{rep:?}"
    );
    let rep = pass(&r, objects(1), rep.resume.as_ref()).await;
    // b had its turn; the queue's end was reached, so the next pass starts at the front.
    assert_eq!((rep.failed, rep.resume.clone()), (1, None), "{rep:?}");
    r.s3[0].state().refuse_puts = false;
    let rep = pass(&r, objects(10), rep.resume.as_ref()).await;
    assert_eq!((rep.moved, rep.resume.clone()), (2, None), "{rep:?}");
}

/// Rounds visit every listed project once, starting one later each round, and forget the
/// cursors of projects no longer listed.
#[test]
fn rounds_rotate_and_keep_cursors() {
    let mut rot = Rotation::default();
    let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(rot.round(list(&["b", "a", "c"])), list(&["a", "b", "c"]));
    let stopped = MoveReport {
        resume: Some(at("k")),
        ..MoveReport::default()
    };
    rot.record("b", &stopped);
    rot.record("c", &stopped);
    assert_eq!(rot.cursor("b"), Some(&at("k")));
    assert_eq!(rot.round(list(&["a", "b", "c"])), list(&["b", "c", "a"]));
    rot.record("b", &MoveReport::default());
    assert_eq!(
        rot.cursor("b"),
        None,
        "a pass that reached the end starts at the front"
    );
    assert_eq!(rot.round(list(&["a", "b"])), list(&["a", "b"]));
    assert_eq!(rot.cursor("c"), None, "c is gone");
    assert!(rot.round(Vec::new()).is_empty());
}
