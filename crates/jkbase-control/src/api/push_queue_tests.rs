//! A push that finds the project's deploy lock held is built once the lock frees, whatever held it.

use super::DeployLockGuard;
use super::builds::record_refused_push;
use super::git::queue_git_push;
use super::{AppState, data_dir};
use crate::git_http::bare_repo_path;
use crate::logstore::LogStore;
use crate::store::{Project, ProjectState, Store};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

/// Project `app` with one commit pushed, and what its build callback was called for.
fn pushed(dir: &std::path::Path) -> (Arc<AppState>, UnboundedReceiver<()>) {
    let hosting = dir.join("data/hosting");
    std::fs::create_dir_all(&hosting).unwrap();
    let store = Store::open(&dir.join("db.redb")).unwrap();
    store
        .create_project(&Project {
            id: "app".into(),
            name: "app".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    let mut state = AppState::new(store, LogStore::new(dir.join("logs")), hosting);
    let (tx, builds) = tokio::sync::mpsc::unbounded_channel();
    state.build_callback = Some(Arc::new(move |_| {
        tx.send(()).unwrap();
        Box::pin(async { anyhow::bail!("test stub") })
    }));
    let repo = bare_repo_path(data_dir(&state), "app");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", "--bare"]);
    // The empty tree.
    let tree = git(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let commit = git(&["commit-tree", &tree, "-m", "one"]);
    git(&["update-ref", "refs/heads/main", &commit]);
    (Arc::new(state), builds)
}

async fn built(builds: &mut UnboundedReceiver<()>) {
    tokio::time::timeout(Duration::from_secs(15), builds.recv())
        .await
        .expect("the push is built")
        .unwrap();
}

#[tokio::test]
async fn whatever_held_the_lock_the_push_is_built_when_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (state, mut builds) = pushed(dir.path());
    let restart = DeployLockGuard::try_acquire(&state, "app", "t").ok();
    assert!(restart.is_some());
    queue_git_push(&state, "app".into(), "t".into());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(builds.try_recv().is_err(), "not while it is held");
    drop(restart);
    built(&mut builds).await;
    assert!(state.pending_git_pushes.lock().unwrap().is_empty());
}

/// The holder was gone before the push joined the queue.
#[tokio::test]
async fn a_push_that_joins_too_late_is_built_too() {
    let dir = tempfile::tempdir().unwrap();
    let (state, mut builds) = pushed(dir.path());
    queue_git_push(&state, "app".into(), "t".into());
    built(&mut builds).await;
}

#[tokio::test]
async fn refused_pushes_do_not_pile_up() {
    let dir = tempfile::tempdir().unwrap();
    let (state, _builds) = pushed(dir.path());
    let mut last = 0;
    for _ in 0..22 {
        last = record_refused_push(&state, "app", "t", "c", "over")
            .ok()
            .unwrap();
    }
    let builds = state.store.list_builds("app").unwrap();
    assert_eq!(builds.len(), 20);
    assert_eq!(builds[0].build_id, last);
}
