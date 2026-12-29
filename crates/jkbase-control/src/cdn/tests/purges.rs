use super::*;

fn file(p: &str) -> CdnPurge {
    CdnPurge::File(p.into())
}

async fn all(w: &World) -> Vec<String> {
    w.bunny.calls();
    while w.cdn.purge_round().await.unwrap() {}
    w.bunny.calls()
}

#[tokio::test]
async fn files_are_purged_by_address_and_many_as_one() {
    let w = World::new(2);
    w.on("a").await.unwrap();
    // No zone, so nothing to purge.
    w.cdn.purge("b", CdnPurge::Everything).unwrap();
    w.cdn.purge("nobody", file("/x")).unwrap();
    assert_eq!(all(&w).await, Vec::<String>::new());
    w.cdn.purge("a", file("/1")).unwrap();
    w.cdn.purge("a", file("/2")).unwrap();
    w.cdn.purge("a", file("/1")).unwrap();
    let sent = [
        "purge file",
        "  a.files.test/2",
        "purge file",
        "  a.files.test/1",
    ];
    assert_eq!(all(&w).await, sent);
    // A tenant writing in a loop costs the account one purge.
    for i in 0..1000 {
        w.cdn.purge("a", file(&format!("/{i}"))).unwrap();
    }
    assert_eq!(all(&w).await, ["purge 11"]);
    w.cdn.purge("a", file(&"/long".repeat(1000))).unwrap();
    assert_eq!(all(&w).await, ["purge 11"]);
    assert!(!w.store.cdn_purges_waiting("a").unwrap());
}

#[tokio::test]
async fn a_failed_purge_stays_and_a_later_one_isnt_lost() {
    let mut w = World::new(1);
    w.on("a").await.unwrap();
    w.cdn.purge("a", file("/1")).unwrap();
    w.bunny.down();
    assert!(!w.cdn.purge_round().await.unwrap());
    w.restart();
    assert!(w.store.cdn_purges_waiting("a").unwrap());
    // The file changes again while its purge is on the way.
    let (zone, what, n) = w
        .store
        .cdn_next_purges(crate::auth::timestamp())
        .unwrap()
        .remove(0);
    assert_eq!((zone, what), (11, file("/1")));
    w.cdn.purge("a", file("/1")).unwrap();
    w.store.cdn_purge_done(zone, n).unwrap();
    assert!(w.store.cdn_purges_waiting("a").unwrap());
    all(&w).await;
    // Emptied, the numbers go on: an old answer finishes nothing new.
    w.cdn.purge("a", file("/1")).unwrap();
    w.store.cdn_purge_done(zone, n).unwrap();
    assert!(w.store.cdn_purges_waiting("a").unwrap());
}

#[tokio::test]
async fn one_projects_purges_dont_hold_up_anothers() {
    let w = World::new(2);
    w.on("a").await.unwrap();
    w.on("b").await.unwrap();
    for i in 0..10 {
        w.cdn.purge("a", file(&format!("/{i}"))).unwrap();
    }
    w.cdn.purge("b", file("/b")).unwrap();
    w.bunny.calls();
    w.cdn.purge_round().await.unwrap();
    assert!(w.bunny.calls().contains(&"  b.files.test/b".into()));
}

#[tokio::test]
async fn a_deleted_projects_purges_go_with_it() {
    let w = World::new(1);
    w.on("a").await.unwrap();
    w.cdn.purge("a", file("/1")).unwrap();
    w.store.tombstone_project("a").unwrap();
    assert_eq!(all(&w).await, Vec::<String>::new());
    let _ = w.cdn.finish_retiring("a", NOW).await;
    w.cdn
        .finish_retiring("a", NOW + DNS_WAIT_SECS)
        .await
        .unwrap();
    assert!(
        w.store
            .cdn_next_purges(crate::auth::timestamp())
            .unwrap()
            .is_empty()
    );
}
