//! The access map in force across versions. The deploy paths are in
//! `tests/deploy_precheck/access_map.rs`.

use super::*;
use jkbase_common::config::{AccessClass, AccessMap};

fn map(prefixes: &[&str]) -> AccessMap {
    let public = [(
        "assets".to_string(),
        prefixes.iter().map(|p| p.to_string()).collect(),
    )];
    AccessMap::from_tables(&public.into(), &Default::default(), &Default::default()).unwrap()
}

fn project(store: &Store) -> Project {
    store
        .create_project(&Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        })
        .unwrap();
    store.get_project("p").unwrap().unwrap()
}

fn on(store: &Store, project: &mut Project, version: u64) {
    project.current_version = Some(version);
    store.update_project(project).unwrap();
}

fn public(store: &Store, key: &str) -> bool {
    store.project_access_map("p").unwrap().class("assets", key) == AccessClass::Public
}

/// A server that died between the version's move and the commit point: the narrower map holds,
/// and keeps holding through a schema push and a refused deploy.
#[test]
fn an_uncommitted_narrowing_outlives_the_versions_after_it() {
    let (store, _p) = tmp_db();
    let mut p = project(&store);
    store.stage_access(&p, 1, &map(&["a/", "b/"])).unwrap();
    assert!(!public(&store, "a/k"), "staged only");
    on(&store, &mut p, 1);
    assert!(!public(&store, "a/k"), "not committed");
    store.commit_access(&p, 1).unwrap();
    assert!(public(&store, "a/k") && public(&store, "b/k"));

    store.stage_access(&p, 2, &map(&["a/", "c/"])).unwrap();
    assert!(public(&store, "b/k"), "the version hasn't moved");
    on(&store, &mut p, 2);
    let narrowed = || public(&store, "a/k") && !public(&store, "b/k") && !public(&store, "c/k");
    assert!(narrowed());

    store.stage_same_access(&p, 3).unwrap();
    on(&store, &mut p, 3);
    store.commit_access(&p, 3).unwrap();
    assert!(narrowed(), "a schema push");

    store.stage_access(&p, 4, &map(&[""])).unwrap();
    on(&store, &mut p, 4);
    assert!(narrowed());
    on(&store, &mut p, 3);
    assert!(narrowed(), "a refusal whose staged map wasn't removed");
    store.unstage_access(&p, 4).unwrap();
    assert!(narrowed());
}

/// An older server moves versions and leaves the row alone: what it deployed may have closed keys, so
/// a version the row doesn't name opens nothing, and nor does what is carried over from it.
#[test]
fn a_version_the_row_does_not_name_is_private() {
    let (store, _p) = tmp_db();
    let mut p = project(&store);
    store.stage_access(&p, 1, &map(&["a/"])).unwrap();
    on(&store, &mut p, 1);
    store.commit_access(&p, 1).unwrap();
    assert!(public(&store, "a/k"));

    on(&store, &mut p, 2);
    assert!(!public(&store, "a/k"), "moved by an older server");
    store.stage_same_access(&p, 3).unwrap();
    on(&store, &mut p, 3);
    store.commit_access(&p, 3).unwrap();
    assert!(!public(&store, "a/k"), "a schema push on top of it");
    store.stage_access(&p, 4, &map(&["a/"])).unwrap();
    on(&store, &mut p, 4);
    assert!(!public(&store, "a/k"), "not committed");
    store.commit_access(&p, 4).unwrap();
    assert!(public(&store, "a/k"), "a deploy says it again");
}

/// A row a delete left behind says nothing about the slug's next owner.
#[test]
fn another_generations_row_is_private() {
    let (store, _p) = tmp_db();
    let mut old = project(&store);
    store.stage_access(&old, 1, &map(&[""])).unwrap();
    on(&store, &mut old, 1);
    store.commit_access(&old, 1).unwrap();
    assert!(public(&store, "k"));
    let left = store.access_map_row("p").unwrap().unwrap();
    store.delete_project("p").unwrap();
    store.plant_access_map_row("p", &left).unwrap();
    assert!(!public(&store, "k"), "no project");
    let mut new = project(&store);
    on(&store, &mut new, 1);
    assert!(!public(&store, "k"), "the next one, on the same version");
    assert!(store.stage_access(&old, 2, &map(&[""])).is_err());
    store.stage_access(&new, 2, &map(&["a/"])).unwrap();
    on(&store, &mut new, 2);
    store.commit_access(&new, 2).unwrap();
    assert!(public(&store, "a/k") && !public(&store, "k"));
}
