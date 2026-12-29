//! A stranger's lookup for the public files address: what it finds, and what it doesn't.

use super::slow_tier::{Rig, rig};
use super::*;
use jkbase_common::config::AccessMap;
use jkbase_proxy::files::{Found, PublicFiles};

/// `bkt/pub/` is public but for `pub/hole/`, `bkt/sig/` signed.
fn open_up(rig: &Rig, version: u64, public: &[&str]) {
    let table = |prefixes: &[&str]| {
        let prefixes = prefixes.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        [("bkt".to_string(), prefixes)].into()
    };
    let map = AccessMap::from_tables(&table(public), &table(&["sig/"]), &table(&["pub/hole/"]));
    let store = &rig.svc.control;
    let project = store.get_project("proj").unwrap().unwrap();
    store
        .stage_access(&project, version, &map.unwrap())
        .unwrap();
    store.activate_version(&project, version).unwrap();
    let project = store.get_project("proj").unwrap().unwrap();
    store.record_served_deployment(&project, version).unwrap();
}

async fn look(rig: &Rig, project: &str, bucket: &str, key: &str) -> String {
    match rig.svc.open(project, bucket, key).await {
        Ok(Found::File(f)) => {
            let read = |(path, _): &(PathBuf, u64)| std::fs::read(path).unwrap();
            let bytes = f.parts.iter().flat_map(read).collect();
            String::from_utf8(bytes).unwrap()
        }
        Ok(Found::Nothing) => "-".into(),
        Ok(Found::NoProject) => "no project".into(),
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
    assert!(!r.svc.is_public("proj", "bkt", "pub/a").await.unwrap());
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
    let Ok(Found::File(found)) = r.svc.open("proj", "bkt", "pub/a").await else {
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
    assert!(r.svc.is_public("proj", "bkt", "pub/a").await.is_err());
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
    assert!(!root.exists(), "a stranger creates nothing");
    r.svc.control.tombstone_project("proj").unwrap();
    assert_eq!(look(&r, "proj", "bkt", "pub/a").await, "no project");
}
