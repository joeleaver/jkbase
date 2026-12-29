//! P0-CDN-11: the control store was restored from an older copy, and that shows.

use super::restored::LATER;
use super::*;

/// What nothing may do while held.
const GIVES: [&str; 5] = [
    "unblock",
    "configure",
    "add hostname",
    "remove hostname",
    "certificate",
];

impl World {
    /// Copied at `phase`, gone on to `then`, and restored.
    async fn held(phase: &str, then: &str) -> Self {
        let mut w = Self::at(phase).await;
        let copy = w.copy();
        w.go_on_to(then).await;
        w.restore(&copy);
        assert!(w.is_held(), "{phase}, {then}");
        w
    }

    fn is_held(&self) -> bool {
        matches!(self.store.cdn_hold().unwrap(), CdnHold::Restored { .. })
    }

    fn header(&self) -> String {
        let (zone, a) = self.store.cdn_zone_of("a").unwrap().unwrap();
        a.origin_header(zone)
    }

    fn fed(&self) -> bool {
        let of = self.cdn.origin_zone(&self.header(), LATER);
        of.is_some_and(|z| z.may_fetch)
    }

    async fn budget(&self, id: &str, bytes: u64) -> bool {
        let set = self.cdn.set_budget(id, bytes, LATER).await.unwrap();
        set.unwrap().in_force
    }
}

/// Nothing opens or is given out before the resume, though the copy says so and there is budget.
#[tokio::test]
async fn nothing_opens_until_the_resume() {
    let w = World::held("serving", "off").await;
    for at in [LATER, LATER + 60] {
        w.cdn.pass(at).await;
    }
    assert!(w.zone(11).blocked && !w.fed());
    assert_eq!(w.on("b").await, Err(CdnRefusal::Held));
    let why = w.cdn.resume(LATER).await.unwrap_err();
    assert!(why.contains("budget of a"), "{why}");
    let calls = w.bunny.calls();
    let gave = |c: &String| GIVES.iter().any(|g| c.starts_with(g));
    assert!(!calls.iter().any(gave), "{calls:?}");
    w.budget("a", 2 * TB).await;
    w.cdn.resume(LATER + 60).await.unwrap();
    w.cdn.pass(LATER + 120).await;
    assert!(!w.zone(11).blocked && w.fed());
    w.check();
}

/// An honest project goes on through a hold: purged first, and stopped at its budget. One of which
/// that can't be told or done is stopped, by a look and by a budget of 0.
#[tokio::test]
async fn a_serving_project_goes_on_purged_and_is_stopped_at_its_budget() {
    let w = World::held("serving", "serving").await;
    assert!(!w.fed(), "fed before anything was looked at");
    w.cdn.pass(LATER).await;
    assert!(w.fed() && !w.zone(11).blocked && w.zone(11).cap == 2 * TB);
    assert!(w.bunny.calls().contains(&"purge 11".into()));
    // The cap isn't raised again, so neither is what they may spend.
    assert!(w.budget("a", TB + 1).await && w.zone(11).cap == TB + 1);
    assert!(!w.budget("a", 2 * TB).await && w.zone(11).cap == TB + 1);
    w.delivered(11, 2 * TB);
    w.cdn.pass(LATER + 60).await;
    assert!(w.zone(11).blocked && !w.fed());

    for (nameless, look) in [(true, true), (true, false), (false, true), (false, false)] {
        let w = World::held("setting up", "serving").await;
        assert!(!w.zone(11).blocked);
        match nameless {
            true => w.files.missing.store(true, Ordering::Relaxed),
            // After the read: the purge.
            false => w.bunny.fail_in(1, false),
        }
        match look {
            true => w.cdn.pass(LATER).await,
            false => assert!(w.budget("a", 0).await),
        }
        assert!(!w.bunny.still_to_fail());
        assert!(w.zone(11).blocked && !w.fed(), "{nameless}, {look}");
    }
}

/// The zone holds another project's key by now: neither kept, nor stopped, by a look, a stop or a
/// delete.
#[tokio::test]
async fn a_zone_that_is_anothers_by_now_isnt_touched() {
    for held in [true, false] {
        let w = match held {
            true => World::held("serving", "serving").await,
            false => World::at("serving").await,
        };
        w.change(11, |z| {
            let key = TokenKey::new(&"0".repeat(32)).unwrap();
            z.wanted.as_mut().unwrap().token_key = key;
        });
        w.bunny.calls();
        if held {
            w.cdn.pass(LATER).await;
            assert!(!w.fed());
            assert!(!w.budget("a", 0).await);
            let why = w.cdn.resume(LATER).await.unwrap_err();
            assert!(why.contains("zone 11"), "{why}");
        }
        w.store.tombstone_project("a").unwrap();
        let why = w.cdn.finish_retiring("a", LATER).await.unwrap_err();
        assert!(why.contains("left alone"), "{why}");
        let calls = w.bunny.calls();
        assert!(calls.iter().all(|c| c == "read 11"), "{calls:?}");
    }
}
