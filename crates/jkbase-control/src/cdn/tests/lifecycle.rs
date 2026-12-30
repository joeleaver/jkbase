use super::*;

#[tokio::test]
async fn a_zone_is_set_up_in_the_safe_order() {
    let w = World::new(2);
    w.on("a").await.unwrap();
    assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
    let z = w.zone(11);
    assert!(!z.blocked && z.cap == 2 * TB);
    assert!(z.hostnames[0].certificate && z.hostnames[0].force_https);
    assert_eq!(w.files.led("a.files.test").as_deref(), Some("z11.cdn.test"));
    let calls = w.bunny.calls();
    let at = |c: &str| calls.iter().position(|x| x == &format!("{c} 11")).unwrap();
    let order = [
        "configure",
        "purge",
        "cap",
        "add hostname",
        "certificate",
        "unblock",
    ];
    assert!(order.windows(2).all(|p| at(p[0]) < at(p[1])), "{calls:?}");
    // P0-CDN-5: the cap was read back between setting it and the hostname.
    let read = calls[at("cap")..at("add hostname")].iter();
    assert!(read.clone().any(|c| c == "read 11"));
    // Again: the same zone, and nothing changes there.
    w.on("a").await.unwrap();
    let again = w.bunny.calls();
    assert!(
        again.iter().all(|c| c == "read 11" || c == "usage 11"),
        "{again:?}"
    );
    w.check();
}

/// Fail each provider call in turn, before and after it took effect, start the server anew, and
/// the end is the same.
#[tokio::test]
async fn setting_up_survives_a_crash_at_every_call() {
    for done in [false, true] {
        let mut n = 0;
        loop {
            let mut w = World::new(1);
            w.bunny.fail_in(n, done);
            w.on("a").await.unwrap();
            let failed = !w.bunny.still_to_fail();
            w.check();
            w.restart();
            // A file changes before the zone has its hostname: Bunny would refuse the purge.
            (w.cdn.purge("a", CdnPurge::File("/x".into()))).unwrap();
            let unnamed = w.zone(11).hostnames.is_empty();
            w.bunny.calls();
            while w.cdn.purge_round().await.unwrap() {}
            assert!(!unnamed || !w.bunny.calls().contains(&"purge file".into()));
            w.cdn.pass(NOW + 60).await;
            assert_eq!(w.phase("a"), Some(CdnPhase::Serving), "call {n}, {done}");
            let z = w.zone(11);
            assert!(!z.blocked && z.cap == 2 * TB && z.hostnames.len() == 1);
            while w.cdn.purge_round().await.unwrap() {}
            assert!(!w.store.cdn_purges_waiting("a").unwrap());
            w.check();
            if !failed {
                break;
            }
            n += 1;
        }
        assert!(n > 8, "only {n} calls were tried");
    }
}

#[tokio::test]
async fn deleting_survives_a_crash_at_every_call() {
    for done in [false, true] {
        let mut n = 0;
        loop {
            let mut w = World::new(1);
            w.on("a").await.unwrap();
            let secret = w.zone(11).wanted.unwrap().origin_secret;
            w.store.tombstone_project("a").unwrap();
            w.bunny.fail_in(n, done);
            let _ = w.cdn.finish_retiring("a", NOW).await;
            w.check();
            let _ = w.cdn.finish_retiring("a", NOW + DNS_WAIT_SECS).await;
            let failed = !w.bunny.still_to_fail();
            w.check();
            w.restart();
            let _ = w.cdn.finish_retiring("a", NOW + 2 * DNS_WAIT_SECS).await;
            let last = w.cdn.finish_retiring("a", NOW + 3 * DNS_WAIT_SECS).await;
            assert_eq!(last, Ok(Retired::Done), "call {n}, {done}");
            assert!(w.parked(11));
            let z = w.zone(11);
            assert!(z.blocked && z.cap == 1 && z.hostnames.is_empty());
            assert!(z.wanted.unwrap().origin_secret != secret);
            w.check();
            if !failed {
                break;
            }
            n += 1;
        }
        assert!(n > 8, "only {n} calls were tried");
    }
}

#[tokio::test]
async fn deleting_blocks_at_once_and_keeps_the_name_until_dns_is_clear() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    let header = a.origin_header(11);
    assert!(w.cdn.origin_zone(&header, NOW).unwrap().may_fetch);
    w.files.slow.store(true, Ordering::Relaxed);
    w.store.tombstone_project("a").unwrap();
    // Origin feeds it nothing from that moment on.
    assert_eq!(w.cdn.origin_zone(&header, NOW), None);
    let first = w.cdn.finish_retiring("a", NOW).await;
    assert_eq!(first, Ok(Retired::Until(NOW + DNS_WAIT_SECS)));
    assert!(w.zone(11).blocked);
    // However long it takes; and by then somebody has to look. A delete is dated by the clock.
    let late = crate::auth::timestamp() + 86400;
    assert!(w.cdn.finish_retiring("a", late).await.is_err());
    assert_eq!(w.zone(11).hostnames.len(), 1);
    w.files.slow.store(false, Ordering::Relaxed);
    assert!(w.cdn.finish_retiring("a", late).await.is_err());
    // Its record is back, so the wait starts anew.
    w.files.slow.store(true, Ordering::Relaxed);
    assert!(w.cdn.finish_retiring("a", late + 3600).await.is_err());
    w.files.slow.store(false, Ordering::Relaxed);
    assert!(w.cdn.finish_retiring("a", late + 3601).await.is_err());
    assert_eq!(w.zone(11).hostnames.len(), 1);
    w.check();
    let end = late + 3601 + DNS_WAIT_SECS;
    let last = w.cdn.finish_retiring("a", end).await;
    assert_eq!(last, Ok(Retired::Done));
    assert!(w.parked(11));
    // Never anybody's again, not even the same name's.
    w.store.clear_project_tombstone("a").unwrap();
    w.create("a");
    assert_eq!(w.on("a").await, Err(CdnRefusal::NoBudget));
    w.store.cdn_set_budget("a", TB, 0, NOW).unwrap();
    assert_eq!(w.on("a").await, Err(CdnRefusal::PoolEmpty));
    assert_eq!(w.on("b").await, Err(CdnRefusal::PoolEmpty));
    let new = crate::cdn::summary(&w.store, true, "a", NOW)
        .unwrap()
        .unwrap();
    assert!(new.this_month.used_bytes() == 0 && new.notices.is_empty());
}

#[tokio::test]
async fn a_zone_goes_to_one_project_only() {
    let w = World::new(1);
    let (a, b) = tokio::join!(w.on("a"), w.on("b"));
    assert!(a.is_ok() != b.is_ok());
    assert_eq!(
        [a, b].into_iter().find_map(Result::err),
        Some(CdnRefusal::PoolEmpty)
    );
    // Two calls for one project take one zone.
    let w = World::new(3);
    let (x, y) = tokio::join!(w.on("a"), w.on("a"));
    x.unwrap();
    y.unwrap();
    let free = crate::cdn::pool(&w.store, true).unwrap().free;
    assert_eq!(free, 2);
    assert_eq!(w.on("nobody").await, Err(CdnRefusal::NoProject));
    w.store.cdn_set_budget("b", 0, 0, NOW).unwrap();
    assert_eq!(w.on("b").await, Err(CdnRefusal::NoBudget));
    w.check();
}

/// The records may be older than the provider's zones: a copy of the store was restored.
#[tokio::test]
async fn a_free_zone_in_use_is_left_alone() {
    let w = World::new(2);
    let host = jkbase_cdn::ZoneHost {
        name: "someone.example".into(),
        certificate: true,
        force_https: true,
    };
    w.change(11, |z| z.hostnames.push(host.clone()));
    w.bunny.calls();
    w.on("a").await.unwrap();
    assert!(w.parked(11));
    assert!(
        !w.bunny
            .calls()
            .iter()
            .any(|c| c.ends_with(" 11") && c != "read 11")
    );
    assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
    assert!(w.zone(12).wanted.is_some() && w.zone(11).wanted.is_none());
    // Nor is one with traffic, without a cap, with a rule, or gone.
    let w = World::new(5);
    w.change(11, |z| z.usage.delivered = 1);
    w.change(12, |z| z.cap = 0);
    w.change(13, |z| z.foreign_rules = 1);
    w.bunny.remove_zone(ZoneId::new(14).unwrap());
    w.on("a").await.unwrap();
    w.cdn.pass(NOW).await;
    w.cdn.pass(NOW).await;
    assert!([11, 12, 13, 14].iter().all(|z| w.parked(*z)));
    assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
    // The last one of the pool: a plain refusal.
    let w = World::new(1);
    w.change(11, |z| z.foreign_rules = 1);
    assert_eq!(w.on("a").await, Err(CdnRefusal::PoolEmpty));
}

#[tokio::test]
async fn entering_zones_refuses_what_is_used_or_known() {
    let w = World::new(1);
    w.bunny.add_zone(20);
    let refused = w.cdn.add_zones(&[0, 11, 20, 20, 99, 404], NOW).await;
    let ids: Vec<u64> = refused.iter().map(|(z, _)| *z).collect();
    assert_eq!(ids, [0, 11, 20, 99, 404]);
    assert_eq!(crate::cdn::pool(&w.store, true).unwrap().free, 2);
}

#[tokio::test]
async fn switched_off_it_serves_until_dns_is_clear_and_keeps_its_zone() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.cdn.switch_off("a", NOW).await.unwrap();
    assert!(!w.zone(11).blocked);
    assert!(matches!(w.phase("a"), Some(CdnPhase::Leaving { .. })));
    // Thought better of it: no pause.
    w.on("a").await.unwrap();
    assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
    assert!(w.files.led("a.files.test").is_some());
    assert!(!w.bunny.calls().contains(&"block 11".to_string()));
    w.cdn.switch_off("a", NOW).await.unwrap();
    w.cdn.pass(NOW + DNS_WAIT_SECS - 1).await;
    assert!(!w.zone(11).blocked);
    w.cdn.pass(NOW + DNS_WAIT_SECS).await;
    assert_eq!(w.phase("a"), Some(CdnPhase::Off));
    let z = w.zone(11);
    assert!(z.blocked && z.cap == 1 && z.hostnames.is_empty());
    w.check();
    // Off and on again can't empty the pool.
    w.on("a").await.unwrap();
    assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
    assert_eq!(w.zone(11).cap, 2 * TB);
    // Off twice, and off without a zone, is nothing.
    w.cdn.switch_off("b", NOW).await.unwrap();
    w.check();
}

#[tokio::test]
async fn switching_off_survives_a_crash_at_every_call() {
    let mut n = 0;
    loop {
        let mut w = World::new(1);
        w.on("a").await.unwrap();
        w.cdn.switch_off("a", NOW).await.unwrap();
        w.bunny.fail_in(n, true);
        w.cdn.pass(NOW + DNS_WAIT_SECS).await;
        let failed = !w.bunny.still_to_fail();
        w.check();
        w.restart();
        // Half-way, it is switched on again.
        w.on("a").await.unwrap();
        w.cdn.pass(NOW + DNS_WAIT_SECS).await;
        assert_eq!(w.phase("a"), Some(CdnPhase::Serving), "call {n}");
        assert!(!w.zone(11).blocked && w.zone(11).cap == 2 * TB, "call {n}");
        w.check();
        if !failed {
            break;
        }
        n += 1;
    }
    assert!(n > 5);
}

#[tokio::test]
async fn without_a_files_address_nothing_is_touched() {
    let w = World::new(1);
    w.files.missing.store(true, Ordering::Relaxed);
    w.on("a").await.unwrap();
    assert_eq!(w.phase("a"), Some(CdnPhase::SettingUp));
    assert!(w.zone(11).wanted.is_none());
    let s = crate::cdn::summary(&w.store, true, "a", NOW)
        .unwrap()
        .unwrap();
    assert_eq!(s.waiting_for.as_deref(), Some("no files address"));
    // Deleted before it had a name: nothing to wait for.
    w.store.tombstone_project("a").unwrap();
    let done = w.cdn.finish_retiring("a", NOW).await;
    assert_eq!(done, Ok(Retired::Done));
    assert!(w.parked(11));
}

/// Our records call the zone free and it is somebody's; the first look at it fails. Whatever is
/// done with the project then, nothing is written there and nobody else is given it.
#[tokio::test]
async fn nothing_is_written_to_a_zone_that_wasnt_found_unused() {
    for then in ["on", "restart", "delete", "budget"] {
        let mut w = World::new(1);
        // No hostname that would give it away later.
        w.change(11, |z| z.foreign_rules = 1);
        w.bunny.down();
        w.on("a").await.unwrap();
        w.cdn.switch_off("a", NOW).await.unwrap();
        w.on("a").await.unwrap();
        w.cdn.switch_off("a", NOW).await.unwrap();
        w.bunny.mend();
        match then {
            "delete" => {
                w.store.tombstone_project("a").unwrap();
                let done = w.cdn.finish_retiring("a", NOW).await;
                assert_eq!(done, Ok(Retired::Done));
            }
            "budget" => {
                w.cdn.set_budget("a", 5 * TB, NOW).await.unwrap();
                w.cdn.set_budget("a", 0, NOW).await.unwrap();
            }
            _ => {
                if then == "restart" {
                    w.restart();
                }
                assert_eq!(w.on("a").await, Err(CdnRefusal::PoolEmpty));
            }
        }
        w.cdn.pass(NOW + DNS_WAIT_SECS).await;
        let calls = w.bunny.calls();
        assert!(calls.iter().all(|c| c == "read 11"), "{then}: {calls:?}");
        assert_eq!(w.on("b").await, Err(CdnRefusal::PoolEmpty), "{then}");
        assert!(w.parked(11), "{then}");
    }
}

#[tokio::test]
async fn a_zone_is_worked_on_by_one_at_a_time() {
    let w = World::new(1);
    let (x, y, ()) = tokio::join!(w.on("a"), w.on("a"), w.cdn.pass(NOW));
    x.unwrap();
    y.unwrap();
    let calls = w.bunny.calls();
    for once in ["configure 11", "add hostname 11", "unblock 11"] {
        let n = calls.iter().filter(|c| *c == once).count();
        assert_eq!(n, 1, "{once}: {calls:?}");
    }
    assert_eq!(w.phase("a"), Some(CdnPhase::Serving));
}

#[tokio::test]
async fn a_project_deleted_by_an_older_server_loses_its_zone() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    w.store.tombstone_project("a").unwrap();
    w.store.clear_project_tombstone("a").unwrap();
    // As that server would have left it.
    w.store.put_cdn_assignment(11, a);
    w.create("a");
    w.store.cdn_set_budget("a", TB, 0, NOW).unwrap();
    assert_eq!(w.on("a").await, Err(CdnRefusal::StillRetiring));
    w.cdn.pass(NOW).await;
    w.cdn.pass(NOW + DNS_WAIT_SECS).await;
    assert!(w.parked(11));
    // The new project's budget is its own.
    assert_eq!(w.on("a").await, Err(CdnRefusal::PoolEmpty));
}

#[tokio::test]
async fn what_changed_at_the_provider_is_put_right() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.change(11, |z| {
        z.drift.push("VerifyOriginSSL".into());
        z.cap = 0;
    });
    *w.files.cert.lock().unwrap() = "two".into();
    w.bunny.calls();
    w.cdn.pass(NOW).await;
    let z = w.zone(11);
    assert!(z.drift.is_empty() && z.cap == 2 * TB && !z.blocked);
    assert!(w.bunny.calls().contains(&"certificate 11".into()));
    w.cdn.pass(NOW).await;
    assert!(!w.bunny.calls().contains(&"certificate 11".into()));
    // Not somebody else's hostname: a person has to look.
    let host = jkbase_cdn::ZoneHost {
        name: "x.example".into(),
        certificate: false,
        force_https: false,
    };
    w.change(11, |z| z.hostnames.push(host));
    w.cdn.pass(NOW).await;
    let (_, a) = w.store.cdn_zone_of("a").unwrap().unwrap();
    assert!(a.failing.unwrap().contains("x.example"));
}

#[test]
fn only_a_zones_own_secret_opens_origin() {
    let w = World::new(2);
    for id in ["a", "b"] {
        w.store.cdn_take_zone(id, NOW).unwrap().unwrap();
    }
    let of = |id| w.store.cdn_zone_of(id).unwrap().unwrap();
    let ((za, a), (zb, b)) = (of("a"), of("b"));
    let good = a.origin_header(za);
    assert_eq!(w.cdn.origin_zone(&good, NOW).unwrap().project_id, "a");
    let (sa, sb) = (&a.origin_secret.0, &b.origin_secret.0);
    assert_ne!(sa, sb);
    for bad in [
        String::new(),
        ".".into(),
        format!("{za}."),
        sa.clone(),
        format!("{zb}.{sa}"),
        format!("+{good}"),
        format!("0{good}"),
        format!("{good} "),
        format!("99.{sa}"),
        format!("11.{}", "0".repeat(32)),
    ] {
        assert_eq!(w.cdn.origin_zone(&bad, NOW), None, "{bad:?}");
    }
    // Neither secret shows in a log.
    let shown = format!("{:?}", w.store.cdn_zones().unwrap());
    assert!(!shown.contains(sa.as_str()) && !shown.contains(&a.token_key.0));
}
