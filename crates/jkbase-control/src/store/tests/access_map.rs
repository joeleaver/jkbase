//! The access map in force across versions, races and older servers. The deploy paths are in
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
    row(store)
}

fn row(store: &Store) -> Project {
    store.get_project("p").unwrap().unwrap()
}

fn public(store: &Store, key: &str) -> bool {
    store.project_access_map("p").unwrap().class("assets", key) == AccessClass::Public
}

/// Which of `a/`, `b/` and `c/` are public now.
fn open(store: &Store) -> String {
    let open = |p: &&str| public(store, &format!("{p}/k"));
    ["a", "b", "c"].into_iter().filter(open).collect()
}

/// A deploy's store writes up to its commit point.
fn begin(store: &Store, version: u64, prefixes: &[&str]) {
    let p = row(store);
    store.withdraw_served_deployment("p").unwrap();
    store.stage_access(&p, version, &map(prefixes)).unwrap();
    store.activate_version(&p, version).unwrap();
}

fn deploy(store: &Store, version: u64, prefixes: &[&str]) {
    begin(store, version, prefixes);
    store
        .record_served_deployment(&row(store), version)
        .unwrap();
}

/// What a server from before access maps writes, for each thing it does. It reads and writes
/// served-deployment rows raw: it knows of one form only.
mod older {
    use super::*;

    fn served(store: &Store) -> Option<Vec<u8>> {
        let txn = store.db.begin_read().unwrap();
        let table = txn.open_table(SERVED_DEPLOYMENTS).unwrap();
        table.get("p").unwrap().map(|v| v.value().to_vec())
    }

    pub fn put(store: &Store, bytes: Option<&[u8]>) {
        let txn = store.db.begin_write().unwrap();
        {
            let mut table = txn.open_table(SERVED_DEPLOYMENTS).unwrap();
            match bytes {
                Some(b) => drop(table.insert("p", b).unwrap()),
                None => drop(table.remove("p").unwrap()),
            }
        }
        txn.commit().unwrap();
    }

    /// Its boot deletes a row that it can't read or that its project doesn't serve.
    pub fn boot(store: &Store) {
        let entry = served(store).and_then(|b| serde_json::from_slice::<ServedDeployment>(&b).ok());
        if entry.is_none_or(|e| row(store).current_version != Some(e.version)) {
            put(store, None);
        }
    }

    /// A deploy or rollback that dies before its commit point. Returns the entry it withdrew.
    pub fn begin(store: &Store, version: u64) -> Option<Vec<u8>> {
        let withdrawn = served(store);
        put(store, None);
        let mut p = row(store);
        p.current_version = Some(version);
        p.state = ProjectState::Active;
        store.update_project(&p).unwrap();
        withdrawn
    }

    pub fn activate(store: &Store, version: u64) {
        begin(store, version);
        let entry = ServedDeployment {
            deployment_id: format!("older-{}", auth::generate_id()),
            version,
            activated_at: 1,
        };
        put(store, Some(&serde_json::to_vec(&entry).unwrap()));
    }
}

/// A server that dies anywhere in a deploy leaves the narrower map, on either version, and it
/// keeps holding through a schema push and a refused deploy.
#[test]
fn an_uncommitted_narrowing_starts_at_staging_and_outlives_the_versions_after_it() {
    let (store, _p) = tmp_db();
    let p = project(&store);
    store.stage_access(&p, 1, &map(&["a/", "b/"])).unwrap();
    assert_eq!(open(&store), "", "staged only");
    store.activate_version(&p, 1).unwrap();
    assert_eq!(open(&store), "", "not committed");
    store.record_served_deployment(&p, 1).unwrap();
    assert_eq!(open(&store), "ab");

    store.withdraw_served_deployment("p").unwrap();
    assert_eq!(open(&store), "ab", "nothing staged");
    store.stage_access(&p, 2, &map(&["a/", "c/"])).unwrap();
    assert_eq!(open(&store), "a", "`live` may be on 2 already");
    store.activate_version(&p, 2).unwrap();
    assert_eq!(open(&store), "a");
    store.prune_stale_served_deployments().unwrap();
    assert_eq!(open(&store), "a", "after a restart");

    store.stage_same_access(&p, 3).unwrap();
    store.activate_version(&p, 3).unwrap();
    store.record_served_deployment(&p, 3).unwrap();
    assert_eq!(open(&store), "a", "a schema push");

    let entry = store.withdraw_served_deployment("p").unwrap().unwrap();
    store.stage_access(&p, 4, &map(&["b/"])).unwrap();
    store.activate_version(&p, 4).unwrap();
    assert_eq!(open(&store), "");
    store
        .undo_activation(&p, Some(3), ProjectState::Active)
        .unwrap();
    assert_eq!(open(&store), "", "a refusal, half undone");
    store.unstage_access(&p, 4).unwrap();
    store.put_served_deployment(&p, &entry).unwrap();
    assert_eq!(open(&store), "a");
}

/// An older server moves versions and leaves the row alone. What it deployed may have closed keys,
/// so not even its rollback to the version the row names brings them back.
#[test]
fn an_older_servers_activations_end_the_map() {
    // How it came back to v3: finished, or died before the commit point.
    for finished in [true, false] {
        let (store, _p) = tmp_db();
        project(&store);
        deploy(&store, 3, &["a/"]);
        older::boot(&store);
        assert_eq!(open(&store), "a", "it did nothing yet");
        older::activate(&store, 4);
        assert_eq!(open(&store), "");
        if finished {
            older::activate(&store, 3);
        } else {
            older::begin(&store, 3);
        }
        assert_eq!(row(&store).current_version, Some(3));
        store.prune_stale_served_deployments().unwrap();
        assert_eq!(open(&store), "", "finished: {finished}");

        // A schema push on top of it opens nothing, the next deploy says the map again.
        let p = row(&store);
        store.withdraw_served_deployment("p").unwrap();
        store.stage_same_access(&p, 5).unwrap();
        assert_eq!(open(&store), "");
        store.activate_version(&p, 5).unwrap();
        store.record_served_deployment(&p, 5).unwrap();
        assert_eq!(open(&store), "");
        deploy(&store, 6, &["a/"]);
        assert_eq!(open(&store), "a");
    }
}

/// The same, with the map only staged when the older server took over.
#[test]
fn an_older_server_ends_a_staged_map_too() {
    for (version, finished) in [(3, true), (3, false), (4, true), (4, false)] {
        let (store, _p) = tmp_db();
        project(&store);
        deploy(&store, 3, &["a/", "b/"]);
        begin(&store, 4, &["a/"]);
        assert_eq!(open(&store), "a");
        older::boot(&store);
        older::activate(&store, 5);
        if finished {
            older::activate(&store, version);
        } else {
            older::begin(&store, version);
        }
        assert_eq!(open(&store), "", "v{version}, finished: {finished}");
    }
}

/// An older server's refused deploy puts back the very entry it withdrew: nothing changed.
#[test]
fn an_older_servers_refused_deploy_leaves_the_map() {
    let (store, _p) = tmp_db();
    project(&store);
    deploy(&store, 3, &["a/"]);
    let withdrawn = older::begin(&store, 4);
    let mut p = row(&store);
    p.current_version = Some(3);
    store.update_project(&p).unwrap();
    older::put(&store, withdrawn.as_deref());
    assert_eq!(open(&store), "a");
}

/// Wake, hibernate and the domain cache read the project, then write it. What they read may be
/// from before a deploy moved the version: they must not move it back, which would lose the deploy
/// and leave its files private.
#[test]
fn a_stale_writer_racing_a_deploy_never_moves_the_version_back() {
    type Write = fn(&Store, &Project) -> Result<Project>;
    let writers: [Write; 3] = [
        |s, p| s.set_project_state(p, ProjectState::Hibernated),
        |s, p| s.set_project_state(p, ProjectState::Active),
        |s, p| s.set_project_domains(p, vec!["docs.example.com".into()]),
    ];
    for write in writers {
        let (store, _p) = tmp_db();
        project(&store);
        deploy(&store, 1, &["a/", "b/"]);
        let stale = row(&store);
        begin(&store, 2, &["b/", "c/"]);
        write(&store, &stale).unwrap();
        assert_eq!(row(&store).current_version, Some(2));
        assert_eq!(open(&store), "b", "before the commit point");
        store.record_served_deployment(&row(&store), 2).unwrap();
        write(&store, &stale).unwrap();
        assert_eq!(row(&store).current_version, Some(2));
        assert_eq!(open(&store), "bc");
        assert!(store.get_served_deployment("p").unwrap().is_some());
    }
}

/// What a project goes through between deploys leaves its public files public.
#[test]
fn nothing_but_an_activation_closes_a_map() {
    let (store, path) = tmp_db();
    project(&store);
    deploy(&store, 1, &["a/"]);
    let p = row(&store);
    for state in [
        ProjectState::Hibernated,
        ProjectState::Active,
        ProjectState::NeedsRedeploy,
    ] {
        store.set_project_state(&p, state).unwrap();
        store.set_project_domains(&p, vec![]).unwrap();
        store.prune_stale_served_deployments().unwrap();
        assert_eq!(open(&store), "a", "{state:?}");
    }
    assert_eq!(store.get_served_deployment("p").unwrap(), None);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(open(&store), "a");
    deploy(&store, 2, &["a/", "b/"]);
    assert_eq!(open(&store), "ab");
}

/// The map and the served deployment are one commit.
#[test]
fn a_commit_that_fails_commits_neither() {
    let (store, _p) = tmp_db();
    project(&store);
    deploy(&store, 1, &["a/", "b/"]);
    begin(&store, 2, &["b/", "c/"]);
    // The row went off the version: refused inside the transaction.
    let p = row(&store);
    store
        .set_project_state(&p, ProjectState::NeedsRedeploy)
        .unwrap();
    assert!(store.record_served_deployment(&p, 2).is_err());
    assert_eq!(store.get_served_deployment("p").unwrap(), None);
    assert_eq!(open(&store), "b");
}

/// A row a delete left behind says nothing about the slug's next owner.
#[test]
fn another_generations_row_is_private() {
    let (store, _p) = tmp_db();
    let old = project(&store);
    deploy(&store, 1, &[""]);
    assert!(public(&store, "k"));
    let left = store.access_map_row("p").unwrap().unwrap();
    let entry = store.get_served_deployment("p").unwrap().unwrap();
    store.delete_project("p").unwrap();
    store.plant_access_map_row("p", &left).unwrap();
    assert!(!public(&store, "k"), "no project");
    let new = project(&store);
    store.activate_version(&new, 1).unwrap();
    store.put_served_deployment(&new, &entry).unwrap();
    assert!(!public(&store, "k"), "the next one, even on the same entry");
    assert!(store.stage_access(&old, 2, &map(&[""])).is_err());
    deploy(&store, 2, &["a/"]);
    assert!(public(&store, "a/k") && !public(&store, "k"));
}
