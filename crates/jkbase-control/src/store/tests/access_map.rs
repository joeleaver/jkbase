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

    store.settle_access(&p).unwrap();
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

/// A row a delete left behind says nothing about the slug's next owner.
#[test]
fn another_generations_row_is_private() {
    let (store, _p) = tmp_db();
    let old = project(&store);
    store.stage_access(&old, 1, &map(&[""])).unwrap();
    store.commit_access(&old, 1).unwrap();
    assert!(public(&store, "k"));
    let left = store.access_map_row("p").unwrap().unwrap();
    store.delete_project("p").unwrap();
    store.plant_access_map_row("p", &left).unwrap();
    assert!(!public(&store, "k"), "no project");
    let new = project(&store);
    assert!(!public(&store, "k"), "the next one");
    assert!(store.stage_access(&old, 2, &map(&[""])).is_err());
    store.stage_access(&new, 1, &map(&["a/"])).unwrap();
    store.commit_access(&new, 1).unwrap();
    assert!(public(&store, "a/k") && !public(&store, "k"));
}
