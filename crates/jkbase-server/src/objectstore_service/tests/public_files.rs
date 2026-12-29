//! A stranger's lookup for the public files address: what it finds, and what it doesn't.

use super::slow_tier::{Rig, rig};
use super::*;
use futures_util::StreamExt;
use jkbase_common::config::AccessMap;
use jkbase_proxy::files::{FilesAddress, FilesConfig, Found, PublicFiles, Still};
use std::cell::Cell;

/// `bkt/pub/` is public but for `pub/hole/`, `bkt/sig/` signed.
fn open_up(rig: &Rig, version: u64, public: &[&str]) {
    open_up_of(rig, "proj", version, public);
}

fn open_up_of(rig: &Rig, id: &str, version: u64, public: &[&str]) {
    let table = |prefixes: &[&str]| {
        let prefixes = prefixes.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        [("bkt".to_string(), prefixes)].into()
    };
    let map = AccessMap::from_tables(&table(public), &table(&["sig/"]), &table(&["pub/hole/"]));
    let store = &rig.svc.control;
    let project = store.get_project(id).unwrap().unwrap();
    store.withdraw_served_deployment(id).unwrap();
    store
        .stage_access(&project, version, &map.unwrap())
        .unwrap();
    store.activate_version(&project, version).unwrap();
    let project = store.get_project(id).unwrap().unwrap();
    store.record_served_deployment(&project, version).unwrap();
}

/// [`PublicFiles::open`] on a thread of its own, as the address calls it.
async fn open(rig: &Rig, project: &str, bucket: &str, key: &str) -> anyhow::Result<Found> {
    let (svc, of) = (rig.svc.clone(), [project, bucket, key].map(String::from));
    let look = move || svc.open(&of[0], &of[1], &of[2]);
    tokio::task::spawn_blocking(look).await.unwrap()
}

async fn look(rig: &Rig, project: &str, bucket: &str, key: &str) -> String {
    match open(rig, project, bucket, key).await {
        Ok(Found::File(f)) => {
            let read = |(path, _): &(PathBuf, u64)| std::fs::read(path).unwrap();
            let bytes = f.parts.iter().flat_map(read).collect();
            String::from_utf8(bytes).unwrap()
        }
        Ok(Found::Nothing) => "-".into(),
        Ok(Found::NoProject) => "no project".into(),
        Ok(Found::NotOpen) => "not open".into(),
        Err(_) => "error".into(),
    }
}

async fn full_rig(tag: &str) -> Rig {
    let r = rig(tag, 1 << 30, 1 << 30).await;
    for key in ["pub/a", "pub/hole/a", "sig/a", "other"] {
        let (st, e) = r.put(&format!("/bkt/{key}"), key, None).await;
        assert_eq!(st, StatusCode::OK, "{e}");
    }
    r
}

#[tokio::test]
async fn only_public_objects_are_found() {
    let r = full_rig("pf-classes").await;
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "-", "no map yet");
    open_up(&r, 1, &["pub/"]);
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "pub/a");
    let long = format!("pub/{}", "k".repeat(2000));
    for key in [
        "pub/hole/a",
        "sig/a",
        "other",
        "pub/none",
        "pub/",
        "",
        &long,
    ] {
        assert_eq!(look(&r, "proj", "bkt", key).await, "-", "{key}");
    }
    for bucket in ["none", "Bad_Name", "..", ""] {
        assert_eq!(look(&r, "proj", bucket, "pub/a").await, "-", "{bucket}");
    }
    for project in ["none", "..", "", "PROJ"] {
        assert_eq!(look(&r, project, "bkt", "pub/a").await, "no project");
    }
    // Closed by the next deploy.
    open_up(&r, 2, &["new/"]);
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "-");
}

/// What a running download goes by.
#[tokio::test]
async fn a_file_is_public_until_it_is_closed_or_deleted() {
    let r = full_rig("pf-still").await;
    open_up(&r, 1, &["pub/"]);
    let Ok(Found::File(found)) = open(&r, "proj", "bkt", "pub/a").await else {
        panic!("not found");
    };
    let still = |map| match r.svc.still_public("proj", "bkt", "pub/a", map) {
        Ok(Still::Public(map)) => Some(map),
        Ok(Still::Gone) => None,
        other => panic!("{other:?}"),
    };
    assert_eq!(still(found.map), Some(found.map));
    assert_eq!(r.put("/bkt/pub/a", "newer", None).await.0, StatusCode::OK);
    assert_eq!(still(found.map), Some(found.map), "overwritten");
    open_up(&r, 2, &["pub/", "new/"]);
    let map = still(found.map).unwrap();
    assert!(
        map != found.map && still(map) == Some(map),
        "by another map"
    );
    open_up(&r, 3, &["new/"]);
    assert_eq!(still(map), None, "closed");
    open_up(&r, 4, &["pub/"]);
    assert!(still(map).is_some());
    let entry = r.svc.project_entry("proj").await.unwrap();
    entry.store.delete_object("bkt", "pub/a").await.unwrap();
    assert_eq!(still(map), None, "deleted");
}

/// Closed while it is looked up, a secret written there, removed, and opened again: neither that
/// version nor any other is found by a map that wasn't in force all along.
#[tokio::test]
async fn a_map_that_changed_meanwhile_does_not_speak_for_what_was_found() {
    let r = full_rig("pf-between").await;
    open_up(&r, 1, &["pub/"]);
    let looks = Cell::new(0);
    let found = r.svc.open_public("proj", "bkt", "pub/a", || {
        looks.set(looks.get() + 1);
        if looks.get() == 1 {
            open_up(&r, 2, &["new/"]);
        }
    });
    assert!(matches!(found, Ok(Found::Nothing)), "closed");

    // Closed and opened again: the same map word for word, and looked up anew.
    open_up(&r, 3, &["pub/"]);
    looks.set(0);
    let found = r.svc.open_public("proj", "bkt", "pub/a", || {
        looks.set(looks.get() + 1);
        if looks.get() == 1 {
            open_up(&r, 4, &["new/"]);
            open_up(&r, 5, &["pub/"]);
        }
    });
    assert!(matches!(found, Ok(Found::File(_))));
    assert_eq!(looks.get(), 2);
}

/// An object on the slow tier under a prefix that has become public since: never read for a
/// stranger, moved or not.
#[tokio::test]
async fn a_slow_object_is_not_found() {
    let r = full_rig("pf-slow").await;
    let (st, e) = r.put("/bkt/pub/slow", "cold", Some("STANDARD_IA")).await;
    assert_eq!(st, StatusCode::OK, "{e}");
    open_up(&r, 1, &["pub/"]);
    assert_eq!(look(&r, "proj", "bkt", "pub/slow").await, "-");
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "pub/a");
}

/// What was looked up is what is sent, whatever happens to the key meanwhile.
#[tokio::test]
async fn the_version_found_stays_while_it_is_held() {
    let r = full_rig("pf-pin").await;
    open_up(&r, 1, &["pub/"]);
    let Ok(Found::File(found)) = open(&r, "proj", "bkt", "pub/a").await else {
        panic!("not found");
    };
    assert_eq!(r.put("/bkt/pub/a", "newer", None).await.0, StatusCode::OK);
    let entry = r.svc.project_entry("proj").await.unwrap();
    entry.store.collect_garbage().await.unwrap();
    assert_eq!(std::fs::read(&found.parts[0].0).unwrap(), b"pub/a");
    assert_eq!(
        (found.size, look(&r, "proj", "bkt", "pub/a").await),
        (5, "newer".into())
    );
    let old = found.parts[0].0.clone();
    drop(found);
    entry.store.collect_garbage().await.unwrap();
    assert!(!old.exists());
}

/// A map that can't be read says nothing about who may read what.
#[tokio::test]
async fn an_unreadable_map_is_an_error() {
    let r = full_rig("pf-map").await;
    open_up(&r, 1, &["pub/"]);
    r.svc
        .control
        .plant_access_map_row("proj", b"not a map")
        .unwrap();
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "error");
    let map = [0; 32];
    assert!(r.svc.still_public("proj", "bkt", "pub/a", map).is_err());
}

#[tokio::test]
async fn a_project_being_deleted_or_without_a_store_has_none() {
    let r = full_rig("pf-delete").await;
    open_up(&r, 1, &["pub/"]);
    let gates = r.svc.gates.clone();
    let drained = gates.drain("proj", Duration::from_secs(5)).await.ok();
    assert!(drained.is_some());
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "-");
    r.svc.invalidate("proj");
    let root = r.dir.join("data/objectstore/proj");
    std::fs::remove_dir_all(&root).unwrap();
    drop(drained);
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "-");
    let opened = r.svc.open_in_turn("proj").await;
    assert!(
        opened.is_ok() && !root.exists(),
        "a stranger creates nothing"
    );
    r.svc.control.tombstone_project("proj").unwrap();
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "no project");
}

/// Stores that take for ever to open, more of them than have a turn at once, each with as many
/// visitors as a project may have lookups: another project's downloads go on, its files are found,
/// and its own store is opened.
#[tokio::test(flavor = "multi_thread")]
async fn stores_that_take_long_to_open_hold_up_no_other_project() {
    let r = full_rig("pf-opening").await;
    let big = "x".repeat(1 << 20);
    assert_eq!(r.put("/bkt/pub/big", &big, None).await.0, StatusCode::OK);
    open_up(&r, 1, &["pub/"]);
    let mut cfg = FilesConfig::new("example.test");
    cfg.recheck = Duration::ZERO;
    let files = FilesAddress::new(cfg, r.svc.clone(), Default::default()).unwrap();
    let get = |project: &str, key: &str| {
        let (files, host) = (files.clone(), format!("{project}.files.example.test"));
        let req = HttpRequest::get(format!("/bkt/{key}")).body(()).unwrap();
        async move { files.answer(&host, &req).await }
    };
    let mut running = Body::new(get("proj", "pub/big").await.into_body()).into_data_stream();
    let mut got = running.next().await.unwrap().unwrap().len();

    let (mut stuck, mut visitors) = (Vec::new(), tokio::task::JoinSet::new());
    for n in 0..12 {
        let id = format!("stuck-{n}");
        mk_project(&r.svc.control, &id, "tenant-y");
        open_up_of(&r, &id, 1, &["pub/"]);
        std::fs::create_dir_all(r.dir.join("data/objectstore").join(&id)).unwrap();
        stuck.push(r.svc.opening_gate(&id).lock_owned().await);
        for _ in 0..4 {
            visitors.spawn(get(&id, "pub/a"));
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    let others = async {
        assert_eq!(get("proj", "pub/a").await.status(), 200);
        let chunk = running.next().await.unwrap().unwrap();
        got += chunk.len();
        r.svc.invalidate("proj");
        assert_eq!(get("proj", "pub/a").await.status(), 200);
        while let Some(chunk) = running.next().await {
            got += chunk.unwrap().len();
        }
    };
    let others = tokio::time::timeout(Duration::from_secs(20), others).await;
    assert!(others.is_ok(), "held up");
    assert_eq!(got, big.len());
    assert!(visitors.try_join_next().is_none(), "still waiting");
}
