//! A part list that can't be fetched: what the server makes of the copies naming it.

use super::*;

fn refuse(w: &World, key: &str) {
    let key = key.to_string();
    w.provider.lock().faults = Some(Box::new(move |_, m, path, q| {
        let hit = m == Method::GET && path.ends_with(&key) && !q.contains("retention");
        hit.then_some(Fault::Refuse)
    }));
}

/// Two copies with one list, both good, and the key of the list. Something is marked as gone, as
/// nearly always: a database copy the keeper itself deleted.
async fn two_with_one_list(w: &mut World) -> ([(Sent, Server); 2], String, String) {
    let db = ItemId::random();
    let old = w.database(db, "good old").await;
    w.keep().await;
    w.tick(DAY);
    w.database(db, "good new").await;
    while w.there(&old) {
        w.keep().await;
        w.tick(DAY);
    }
    let part = w.file("part", FileRole::Part).await;
    let list = w.list(std::slice::from_ref(&part)).await;
    let item = ItemId::random();
    let mut copies = Vec::new();
    for n in 1..=2 {
        let parts = std::slice::from_ref(&part);
        copies.push(w.files(item, n, list.clone(), parts).await);
        w.keep().await;
        w.tick(DAY);
    }
    let copies = copies.into_iter().map(|c| {
        let server = Server::of(&c);
        server.reads(&w.report());
        assert!(server.good());
        (c, server)
    });
    let copies: Vec<_> = copies.collect();
    let store = crate::notes::Store::new(&w.setup.state_dir);
    assert!(!store.mark_lost(None, None).unwrap().0.is_empty());
    let keys = (names::object(&list.id), names::object(&part.id));
    (copies.try_into().ok().unwrap(), keys.0, keys.1)
}

fn told(r: &KeeperReport, c: &Sent) -> Option<bool> {
    let v = r.verdicts.iter().find(|v| v.copy == c.name);
    v.map(|v| v.good)
}

/// For a day or three: no copy has a verdict, and the server takes none back. When it lasts, it
/// does; and the first run that gets the list makes them good again.
#[tokio::test]
async fn a_list_not_served_for_a_moment_takes_no_verdict_back() {
    let mut w = World::new().await;
    let (copies, list, _) = two_with_one_list(&mut w).await;
    for (days, good) in [(1, true), (3, true), (4, false)] {
        refuse(&w, &list);
        for _ in 0..days {
            let r = w.go().await.unwrap().report;
            assert!(matches!(r.deletion, Deletion::Blocked(_)));
            for (c, server) in &copies {
                assert_eq!(told(&r, c), None);
                server.reads(&r);
            }
            w.tick(DAY);
        }
        for (_, server) in &copies {
            assert_eq!(server.good(), good, "after {days} days");
            assert!(!server.bad());
            let newest = server.store.newest_checked_copy(&server.item, true, w.now);
            assert_eq!(newest.unwrap().is_some(), good, "after {days} days");
        }
        w.provider.lock().faults = None;
        let r = w.go().await.unwrap().report;
        for (c, server) in &copies {
            assert_eq!(told(&r, c), Some(true));
            server.reads(&r);
            assert!(server.good());
        }
        w.tick(DAY);
    }
}

/// The part was really gone meanwhile, and what came back isn't it: no report calls a copy good,
/// and the server doesn't either once the list is served.
#[tokio::test]
async fn a_part_gone_while_its_list_is_not_served_is_never_told_good() {
    let mut w = World::new().await;
    let (copies, list, part) = two_with_one_list(&mut w).await;
    refuse(&w, &list);
    let mut lost = take(&w, &part);
    lost.body.iter_mut().for_each(|b| *b ^= 0x55);
    for day in 0..6 {
        match day {
            1 => give(&w, &lost),
            2 => w.provider.lock().faults = None,
            _ => {}
        }
        let r = w.go().await.unwrap().report;
        for (c, server) in &copies {
            let expected = (day >= 2).then_some(false);
            assert_eq!(told(&r, c), expected, "day {day}");
            server.reads(&r);
            assert!(day < 2 || server.bad(), "day {day}");
        }
        w.tick(DAY);
    }
}
