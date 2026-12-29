use super::*;
use crate::store::CdnStop;
use jkbase_common::cdn::{CdnPace, CdnState};

fn told(w: &World) -> Vec<(String, u8)> {
    let s = crate::cdn::summary(&w.store, true, "a", NOW)
        .unwrap()
        .unwrap();
    s.notices
        .iter()
        .map(|n| (n.month.clone(), n.percent))
        .collect()
}

fn state(w: &World, now: u64) -> CdnState {
    let s = crate::cdn::summary(&w.store, true, "a", now).unwrap();
    s.unwrap().state
}

#[tokio::test]
async fn a_raise_while_serving_changes_only_the_cap() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.delivered(11, TB);
    w.cdn.pass(NOW).await;
    w.bunny.calls();
    let set = w.cdn.set_budget("a", 5 * TB, NOW).await.unwrap().unwrap();
    assert!(set.in_force && set.used_bytes == TB, "{set:?}");
    assert_eq!(w.zone(11).cap, 5 * TB);
    let calls = w.bunny.calls();
    assert!(
        calls.iter().all(|c| c == "read 11" || c == "cap 11"),
        "{calls:?}"
    );
    // The most there is, and a project that isn't there.
    w.cdn.set_budget("a", u64::MAX, NOW).await.unwrap().unwrap();
    assert_eq!(w.zone(11).cap, i64::MAX as u64);
    assert!(w.cdn.set_budget("x", 1, NOW).await.unwrap().is_none());
}

#[tokio::test]
async fn a_raise_the_provider_doesnt_take_says_so_and_is_repeated() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.bunny.down();
    let set = w.cdn.set_budget("a", 5 * TB, NOW).await.unwrap().unwrap();
    assert!(!set.in_force && set.problem.is_some());
    assert_eq!(w.zone(11).cap, 2 * TB);
    w.bunny.mend();
    w.cdn.pass(NOW).await;
    assert_eq!(w.zone(11).cap, 5 * TB);
}

#[tokio::test]
async fn owners_are_warned_once_per_threshold_and_again_after_a_raise() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    let month = |p: &[u8]| {
        p.iter()
            .map(|p| ("2026-09".to_string(), *p))
            .collect::<Vec<_>>()
    };
    for (gb, want) in [
        (999, &[][..]),
        (1000, &[50]),
        (1500, &[50]),
        (1600, &[80, 50]),
        (1900, &[95, 80, 50]),
    ] {
        w.delivered(11, gb * GB);
        w.cdn.pass(NOW).await;
        w.cdn.pass(NOW).await;
        assert_eq!(told(&w), month(want), "{gb} GB");
    }
    // 1.9 of 3 TB: 50% was told and still holds, 80% will be news again.
    w.cdn.set_budget("a", 3 * TB, NOW).await.unwrap();
    assert_eq!(told(&w).len(), 3);
    w.delivered(11, 2400 * GB);
    w.cdn.pass(NOW).await;
    assert_eq!(told(&w), month(&[80, 95, 80, 50]));
    // Past everything at once: the cut-off is what is told.
    w.cdn.set_budget("a", 6 * TB, NOW).await.unwrap();
    w.delivered(11, 7 * TB);
    w.cdn.pass(NOW).await;
    assert_eq!(told(&w), month(&[100, 80, 95, 80, 50]));
    // A new server doesn't repeat it.
    let mut w = w;
    w.restart();
    w.cdn.pass(NOW).await;
    assert_eq!(told(&w).len(), 5);
}

#[tokio::test]
async fn at_the_budget_it_is_blocked_and_a_raise_opens_it_again() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    let header = a.origin_header(11);
    w.delivered(11, 1500 * GB);
    // What was fetched from us counts too, and comes off the cap.
    w.store.cdn_add_origin_bytes(11, 100 * GB, NOW).unwrap();
    w.cdn.pass(NOW).await;
    assert_eq!(w.zone(11).cap, 1900 * GB);
    assert!(w.cdn.origin_zone(&header, NOW).unwrap().may_fetch);
    w.store.cdn_add_origin_bytes(11, 400 * GB, NOW).unwrap();
    // Origin refuses before any pass.
    assert!(!w.cdn.origin_zone(&header, NOW).unwrap().may_fetch);
    w.cdn.pass(NOW).await;
    assert!(w.zone(11).blocked && w.zone(11).cap == 1500 * GB);
    assert_eq!(state(&w, NOW), CdnState::OverBudget);
    w.bunny.calls();
    w.cdn.pass(NOW).await;
    assert!(!w.bunny.calls().iter().any(|c| c.starts_with("block")));
    let set = w.cdn.set_budget("a", 3 * TB, NOW).await.unwrap().unwrap();
    assert!(set.in_force, "{set:?}");
    assert!(!w.zone(11).blocked && w.zone(11).cap == 2500 * GB);
    assert!(w.cdn.origin_zone(&header, NOW).unwrap().may_fetch);
    assert_eq!(state(&w, NOW), CdnState::On);
    // A budget of 0 stops it, and is never sent as "no limit".
    w.cdn.set_budget("a", 0, NOW).await.unwrap().unwrap();
    assert!(w.zone(11).blocked && w.zone(11).cap >= 1);
    w.check();
}

/// Whichever call of the cut-off or of the reopening fails, the next pass ends it.
#[tokio::test]
async fn cut_off_and_reopening_survive_a_crash_at_every_call() {
    for done in [false, true] {
        for n in 0..12 {
            let mut w = World::new(1);
            w.on("a").await.unwrap();
            w.delivered(11, 2 * TB);
            w.bunny.fail_in(n, done);
            w.cdn.pass(NOW).await;
            w.restart();
            w.cdn.pass(NOW).await;
            assert!(w.zone(11).blocked, "call {n}");
            w.bunny.fail_in(n, done);
            w.cdn.set_budget("a", 4 * TB, NOW).await.unwrap();
            w.restart();
            w.cdn.pass(NOW).await;
            assert!(!w.zone(11).blocked && w.zone(11).cap == 4 * TB, "call {n}");
            assert_eq!(state(&w, NOW), CdnState::On);
            w.check();
        }
    }
}

#[tokio::test]
async fn without_figures_the_cap_stands() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    // Every third call or so fails: no failure may leave more than the budget to spend.
    for n in 0..8 {
        w.bunny.fail_in(n, false);
        w.cdn.pass(NOW + n as u64).await;
        w.bunny.mend();
        assert_eq!(w.zone(11).cap, 2 * TB, "call {n}");
    }
    w.bunny.down();
    w.cdn.pass(NOW + 86400).await;
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    assert!(a.failing.is_some());
    // The owner isn't told what it is about.
    let s = crate::cdn::summary(&w.store, true, "a", NOW)
        .unwrap()
        .unwrap();
    assert!(!s.waiting_for.unwrap().contains("provider"));
    // Figures that go back don't give bytes back.
    w.bunny.mend();
    w.delivered(11, TB);
    w.cdn.pass(NOW).await;
    w.delivered(11, 0);
    w.cdn.pass(NOW).await;
    let s = crate::cdn::summary(&w.store, true, "a", NOW)
        .unwrap()
        .unwrap();
    assert_eq!(s.this_month.delivered_bytes, TB);
}

#[tokio::test]
async fn a_new_month_starts_at_zero_and_opens_the_zone() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.delivered(11, 2 * TB);
    w.cdn.pass(NOW).await;
    assert!(w.zone(11).blocked);
    let october = crate::store::cdn_month(NOW).end_unix;
    w.delivered(11, 0);
    w.cdn.pass(october).await;
    assert!(!w.zone(11).blocked && w.zone(11).cap == 2 * TB);
    let s = crate::cdn::summary(&w.store, true, "a", october)
        .unwrap()
        .unwrap();
    assert_eq!((s.state, s.this_month.used_bytes()), (CdnState::On, 0));
    assert_eq!(s.earlier[0].delivered_bytes, 2 * TB);
    // Warned anew.
    w.delivered(11, TB);
    w.cdn.pass(october + 3 * 86400).await;
    assert_eq!(told(&w)[0], ("2026-10".into(), 50));
}

#[tokio::test]
async fn a_zone_the_provider_stopped_is_an_alarm_and_purged_when_it_is_back() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.change(11, |z| z.live = false);
    w.cdn.pass(NOW).await;
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    assert_eq!(a.stopped, Some(CdnStop::Account));
    assert!(a.failing.unwrap().contains("balance"));
    w.change(11, |z| z.live = true);
    w.bunny.calls();
    w.cdn.pass(NOW).await;
    assert!(w.bunny.calls().contains(&"purge 11".into()));
    assert_eq!(w.store.cdn_zone_of("a").unwrap().unwrap().1.stopped, None);
}

/// A launch cut off for its budget comes back with its cache, but never with a file that was to
/// be purged meanwhile.
#[tokio::test]
async fn a_raise_keeps_the_cache_unless_a_purge_is_waiting() {
    for (waiting, by_cap) in [(false, false), (true, false), (false, true), (true, true)] {
        let w = World::new(1);
        w.on("a").await.unwrap();
        if by_cap {
            // Stopped by the provider before any figure reached us.
            w.change(11, |z| z.live = false);
        } else {
            w.delivered(11, 2 * TB);
            w.cdn.pass(NOW).await;
            assert!(w.zone(11).blocked);
        }
        if waiting {
            w.cdn.purge("a", CdnPurge::File("/gone".into())).unwrap();
        }
        w.bunny.calls();
        let set = w.cdn.set_budget("a", 5 * TB, NOW).await.unwrap().unwrap();
        assert!(set.in_force, "{set:?}");
        assert!(w.zone(11).live && !w.zone(11).blocked);
        let calls = w.bunny.calls();
        let at = |c: &str| calls.iter().position(|x| x == c);
        assert_eq!(at("purge 11").is_some(), waiting, "{calls:?}");
        assert!(at("purge 11") < at("cap 11"), "{calls:?}");
        assert!(!w.store.cdn_purges_waiting("a").unwrap());
    }
}

#[tokio::test]
async fn a_stop_at_the_cap_is_told_from_one_for_the_account() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.change(11, |z| z.live = false);
    w.cdn.pass(NOW).await;
    assert_eq!(state(&w, NOW), CdnState::Stopped);
    // At its cap, and we couldn't read by how much.
    w.delivered(11, 2 * TB);
    w.bunny.fail_in(0, false);
    w.cdn.pass(NOW).await;
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    assert_eq!((a.stopped, a.over_budget), (Some(CdnStop::Cap), false));
    assert_eq!(state(&w, NOW), CdnState::OverBudget);
}

#[tokio::test]
async fn an_owner_hears_how_long_the_budget_lasts_at_this_speed() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    let pace = |now| {
        let s = crate::cdn::summary(&w.store, true, "a", now)
            .unwrap()
            .unwrap();
        s.pace.unwrap()
    };
    w.cdn.pass(NOW).await;
    // Zero is no figure, however long it is read.
    w.cdn.pass(NOW + 3600).await;
    assert!(matches!(pace(NOW + 3600), CdnPace::NoFreshFigures { .. }));
    // 60 GB a minute: 2 TB last half an hour.
    let mut now = NOW + 3600;
    w.bunny.calls();
    for m in 1..=6 {
        now += 60;
        w.delivered(11, m * 60 * GB);
        w.cdn.pass(now).await;
        // It had been quiet for an hour: looked at every five minutes, until something moves.
        assert_eq!(w.bunny.calls().is_empty(), m < 5, "{m}");
    }
    assert!(matches!(pace(now), CdnPace::Measured { ends_unix: Some(e), .. } if e < now + 3600));
    let s = crate::cdn::summary(&w.store, true, "a", now)
        .unwrap()
        .unwrap();
    let hours: Vec<_> = s
        .notices
        .iter()
        .map(|n| (n.hours_left, n.figures_unix))
        .collect();
    // Once, though it was looked at twice; and with the age of what it says.
    assert_eq!(hours.len(), 1, "{hours:?}");
    assert_eq!(hours[0].0, Some(1));
    assert!(s.notices[0].text().contains("just before"));
    // A raise: 20 TB last 5 hours and more, and that is news.
    w.cdn.set_budget("a", 20 * TB, now).await.unwrap();
    w.cdn.pass(now + 1).await;
    let s = crate::cdn::summary(&w.store, true, "a", now)
        .unwrap()
        .unwrap();
    assert_eq!(s.notices[0].hours_left, Some(6));
    // The figures stop moving: no speed, and nothing said on the strength of the old one.
    w.cdn.pass(now + 7200).await;
    assert!(matches!(pace(now + 7200), CdnPace::NoFreshFigures { .. }));
}

/// DNS may lead to a zone before that is on record: the answer to pointing it there was lost, or
/// it was switched off and on again. It is held to the budget all the same, and isn't pointed at
/// with nothing left to spend.
#[tokio::test]
async fn a_zone_visitors_may_reach_is_held_to_the_budget() {
    for off_and_on in [false, true] {
        let w = World::new(1);
        w.files.lost.store(!off_and_on, Ordering::Relaxed);
        w.on("a").await.unwrap();
        if off_and_on {
            w.files.slow.store(true, Ordering::Relaxed);
            w.cdn.switch_off("a", NOW).await.unwrap();
            w.files.lost.store(true, Ordering::Relaxed);
            w.on("a").await.unwrap();
        }
        assert_eq!(w.phase("a"), Some(CdnPhase::Ready));
        assert!(w.files.led("a.files.test").is_some() && !w.zone(11).blocked);
        w.delivered(11, 2 * TB);
        w.cdn.pass(NOW + 60).await;
        assert!(w.zone(11).blocked, "{off_and_on}");
        assert_eq!(told(&w)[0].1, 100);
    }
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.cdn.switch_off("a", NOW).await.unwrap();
    assert!(w.files.led("a.files.test").is_none());
    w.delivered(11, 2 * TB);
    w.on("a").await.unwrap();
    assert!(w.files.led("a.files.test").is_none() && w.zone(11).blocked);
}

#[tokio::test]
async fn a_raise_and_a_stop_at_once_end_as_the_record_says() {
    for (x, y) in [(5 * TB, 0), (0, 5 * TB)] {
        let w = World::new(1);
        w.on("a").await.unwrap();
        w.delivered(11, TB);
        w.cdn.pass(NOW).await;
        let (a, b) = tokio::join!(w.cdn.set_budget("a", x, NOW), w.cdn.set_budget("a", y, NOW));
        a.unwrap();
        b.unwrap();
        let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
        let bytes = w.store.cdn_budget(&a.owner).unwrap().unwrap().bytes;
        assert_eq!(bytes, y);
        assert_eq!((w.zone(11).blocked, a.over_budget), (y == 0, y == 0));
        assert_eq!(w.zone(11).cap, y.max(1));
    }
}

#[tokio::test]
async fn a_failed_purge_on_reopening_keeps_the_zone_closed() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.delivered(11, 2 * TB);
    w.cdn.pass(NOW).await;
    w.cdn.purge("a", CdnPurge::File("/gone".into())).unwrap();
    // The zone is read, then purged.
    w.bunny.fail_in(1, false);
    let set = w.cdn.set_budget("a", 5 * TB, NOW).await.unwrap().unwrap();
    assert!(!set.in_force && set.problem.unwrap().starts_with("purge"));
    assert!(w.zone(11).blocked && w.zone(11).cap == 2 * TB);
    w.cdn.pass(NOW).await;
    assert!(!w.zone(11).blocked && w.zone(11).cap == 5 * TB);
    assert!(!w.store.cdn_purges_waiting("a").unwrap());
}
