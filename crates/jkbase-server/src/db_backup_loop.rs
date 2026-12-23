//! When managed databases are backed up unasked ([RB12]): once a day each, and again soon after a
//! failure ([`failures_before`] says when). What a backup does is `db_ops`.
//!
//! A project can make its own backups fail, or hang for as long as they may. So retries are kept
//! from costing anybody else: one worker runs them one at a time, which leaves the other of the
//! host's permits ([`DB_BACKUP_MAX_CONCURRENT`](crate::db_ops::DB_BACKUP_MAX_CONCURRENT)) to first
//! attempts and owners, and it takes the project that failed least often first. Pauses that grow to a
//! day bound what one project gets of it.
//!
//! Single-host owns all projects today (mirrors `scheduler_loop`); a future HA layer gates on
//! ownership.

use crate::db_backup_prune::prune;
use crate::db_ops::{DbBackupCtx, now_ms, run_db_backup, run_permitted_backup};
use crate::db_retention::failures_before;
use jkbase_control::store::{Project, Store};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{error, info, warn};

const NIGHTLY_TICK: Duration = Duration::from_secs(30 * 60);
/// How often the retry worker looks: well within the shortest pause.
const RETRY_TICK: Duration = Duration::from_secs(5 * 60);

/// A project whose database is due for a backup now.
struct Due {
    project: Project,
    /// How many attempts in a row failed since its last good one.
    failures: usize,
    /// When the last of them, or of all, began.
    last_ms: u64,
}

/// The deployed databases due at `now_ms`, but for those being backed up already (single-flight,
/// shared with on-demand).
fn all_due(store: &Store, now_ms: u64) -> Vec<Due> {
    let projects = match store.list_projects() {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "automatic db-backups: could not list projects");
            return Vec::new();
        }
    };
    let due = |project: Project| {
        // A managed DB that has been deployed has a minted admin token.
        store.get_db_admin_token(&project.id).ok()??;
        if store.has_active_backup(&project.id).ok()? {
            return None;
        }
        let all = store.list_db_backups(&project.id).ok()?;
        let bad = store.db_copy_found_bad(&project, now_ms / 1000);
        let bad = bad.unwrap_or_else(|e| {
            warn!(project = %project.id, error = %e, "automatic db-backups: can't tell whether its copy is bad");
            None
        });
        Some(Due {
            failures: failures_before(&all, bad, now_ms)?,
            last_ms: all.iter().map(|b| b.created_at_ms).max().unwrap_or(0),
            project,
        })
    };
    projects.into_iter().filter_map(due).collect()
}

/// The retry whose turn it is: fewest failures first, so that one that always fails makes nobody
/// wait who failed once, then the longest waiting. Not one in `tried` whose last attempt began when
/// it did then.
fn next_retry(store: &Store, tried: &HashMap<String, u64>, now_ms: u64) -> Option<Due> {
    all_due(store, now_ms)
        .into_iter()
        .filter(|d| d.failures > 0 && tried.get(&d.project.id) != Some(&d.last_ms))
        .min_by_key(|d| (d.failures, d.last_ms))
}

/// Put an attempt on record; its id.
fn begin(store: &Store, project: &Project) -> Option<String> {
    let tenant = project.tenant_id.as_deref().unwrap_or_default();
    match store.create_db_backup_auto(&project.id, tenant) {
        Ok(row) => Some(row.backup_id),
        Err(e) => {
            warn!(project = %project.id, error = %e, "automatic db-backup: could not record row");
            None
        }
    }
}

/// [`begin`], and prune if that fails: at the limit no backup runs, whose end would, and what could
/// not be deleted before may be by now.
async fn begin_or_prune(
    ctx: &DbBackupCtx,
    project: &Project,
    begin: impl Fn(&Store, &Project) -> Option<String>,
) -> Option<String> {
    let begun = begin(&ctx.store, project);
    if begun.is_none() {
        prune(&ctx.store, &ctx.backups, &project.id).await;
    }
    begun
}

/// Each database's daily backup. `run_db_backup` bounds how many run at once.
pub(crate) async fn db_backup_nightly_loop(ctx: DbBackupCtx) {
    loop {
        tokio::time::sleep(NIGHTLY_TICK).await;
        for due in all_due(&ctx.store, now_ms()) {
            if due.failures > 0 {
                continue; // db_backup_retry_loop's
            }
            if let Some(id) = begin_or_prune(&ctx, &due.project, begin).await {
                tokio::spawn(run_db_backup(ctx.clone(), due.project.id, id));
            }
        }
    }
}

/// The retries of automatic and on-demand backups that failed.
pub(crate) async fn db_backup_retry_loop(ctx: DbBackupCtx) {
    loop {
        tokio::time::sleep(RETRY_TICK).await;
        retry_round(&ctx, now_ms, begin).await;
    }
}

/// Retry what is due by `clock`, one after the other, each put on record by `begin`.
async fn retry_round(
    ctx: &DbBackupCtx,
    clock: impl Fn() -> u64,
    begin: impl Fn(&Store, &Project) -> Option<String>,
) {
    // What the record of each said when it was tried: one whose row can't be written still says
    // that, and must not be tried without end. One that failed again takes its turn anew.
    let mut tried = HashMap::new();
    loop {
        // First, so that who is due is decided when it can start.
        let Ok(permit) = ctx.backup_sem.clone().acquire_owned().await else {
            return;
        };
        let Some(due) = next_retry(&ctx.store, &tried, clock()) else {
            return;
        };
        let project = due.project.id.clone();
        tried.insert(project.clone(), due.last_ms);
        if let Some(id) = begin_or_prune(ctx, &due.project, &begin).await {
            info!(%project, backup = %id, failures = due.failures, "retrying a failed managed-db backup");
            // A task of its own: a panic must not end the retries of all.
            let ctx = ctx.clone();
            let run = async move { run_permitted_backup(&ctx, permit, &project, &id).await };
            if let Err(e) = tokio::spawn(run).await {
                error!(error = %e, "a managed-db backup's retry failed in the server");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_backup_store::BackupStore;
    use crate::db_ops::DB_BACKUP_MAX_CONCURRENT;
    use crate::log_shipper::LogShipper;
    use crate::platform::PlatformState;
    use jkbase_control::logstore::LogStore;
    use jkbase_control::store::{BackupStatus, ProjectState, SentObject};
    use std::path::Path;
    use std::sync::Arc;

    const HOUR: u64 = 60 * 60 * 1000;

    /// A project with a database deployed, of which `failed` backups in a row failed just now.
    fn project(store: &Store, id: &str, failed: usize) {
        let row = Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        };
        store.create_project(&row).unwrap();
        store.mint_db_admin_token(id).unwrap();
        for _ in 0..failed {
            let b = store.create_db_backup_auto(id, "t").unwrap().backup_id;
            store
                .set_db_backup_status(id, &b, BackupStatus::Failed, 0, "")
                .unwrap();
        }
    }

    fn ctx(dir: &Path, store: &Store) -> DbBackupCtx {
        let platform = PlatformState::for_test(dir, store.clone());
        DbBackupCtx {
            platform: Arc::new(tokio::sync::Mutex::new(platform)),
            routing: Default::default(),
            domains: Default::default(),
            shipper: LogShipper::new(LogStore::new(dir.join("logs")), dir.join("cursors")),
            store: store.clone(),
            backups: Arc::new(BackupStore::new(dir)),
            backup_sem: Arc::new(tokio::sync::Semaphore::new(DB_BACKUP_MAX_CONCURRENT)),
            offsite: None,
            relays: jkbase_proxy::db_relay::DbRelayRegistry::new(),
        }
    }

    #[test]
    fn who_failed_least_is_retried_first_and_nobody_twice_for_one_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "a-hostile", 5);
        project(&store, "b-new", 0);
        project(&store, "c-hiccup", 1);
        let now = now_ms();
        let next = |tried: &_, at| next_retry(&store, tried, at).map(|d| d.project.id);
        let mut tried = HashMap::new();
        assert_eq!(next(&tried, now), None, "each pauses first");
        // Its first attempt is the nightly loop's.
        assert_eq!(all_due(&store, now).len(), 1);
        assert_eq!(next(&tried, now + HOUR).as_deref(), Some("c-hiccup"));
        // Both are due.
        assert_eq!(next(&tried, now + 9 * HOUR).as_deref(), Some("c-hiccup"));
        let last = |id: &str| {
            let due = all_due(&store, now + 9 * HOUR);
            due.iter().find(|d| d.project.id == id).unwrap().last_ms
        };
        tried.insert("c-hiccup".to_string(), last("c-hiccup"));
        assert_eq!(next(&tried, now + HOUR), None);
        assert_eq!(next(&tried, now + 9 * HOUR).as_deref(), Some("a-hostile"));
        tried.insert("a-hostile".to_string(), last("a-hostile"));
        assert_eq!(next(&tried, now + 9 * HOUR), None);
    }

    /// One being backed up, by its owner say, isn't due, nor is one that has no database.
    #[test]
    fn what_runs_or_is_not_deployed_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "p", 1);
        assert_eq!(all_due(&store, now_ms() + HOUR).len(), 1);
        store.create_db_backup_auto("p", "t").unwrap();
        assert!(all_due(&store, now_ms() + HOUR).is_empty());
        let row = store.get_project("p").unwrap().unwrap();
        let bare = Project {
            id: "bare".into(),
            ..row
        };
        store.create_project(&bare).unwrap();
        assert!(all_due(&store, now_ms() + HOUR).is_empty());
    }

    /// Today's backup is done, but the copy of it off this host is bad: another is due, once.
    #[test]
    fn a_database_whose_off_host_copy_is_bad_is_due_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "p", 0);
        store.set_deployed_tier("p", "colocated").unwrap();
        let back_up = || {
            let b = store.create_db_backup_auto("p", "t").unwrap().backup_id;
            store
                .set_db_backup_status("p", &b, BackupStatus::Complete, 1, "")
                .unwrap();
        };
        back_up();
        let db = store.db_incarnation("p").unwrap().unwrap();
        let item = store
            .db_backup_item("p", &db.project_generation, &db.incarnation)
            .unwrap();
        let sent = SentObject {
            name: "r/1".into(),
            version_id: "v1".into(),
        };
        let now = now_ms() + HOUR;
        store.record_backup_copy(&item, sent, now / 1000).unwrap();
        assert!(all_due(&store, now).is_empty());
        store
            .record_copy_verdict("r/1", "v1", false, now / 1000)
            .unwrap();
        let due = all_due(&store, now);
        assert_eq!((due.len(), due[0].failures), (1, 0));
    }

    /// By the second look its pause after failing again has passed, and by the third the next
    /// hasn't.
    #[tokio::test]
    async fn one_that_failed_again_takes_its_turn_in_the_same_round() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "p", 1);
        let ctx = ctx(dir.path(), &store);
        let start = now_ms();
        let looks = std::cell::Cell::new(0);
        let clock = || {
            looks.set(looks.get() + 1);
            start + if looks.get() == 1 { HOUR } else { HOUR * 3 / 2 }
        };
        retry_round(&ctx, clock, begin).await;
        assert_eq!(store.list_db_backups("p").unwrap().len(), 3);
    }

    /// Its record goes on saying that it is due.
    #[tokio::test]
    async fn one_whose_row_cannot_be_written_is_tried_once_a_round() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "p", 1);
        let ctx = ctx(dir.path(), &store);
        let tries = std::cell::Cell::new(0);
        let unwritable = |_: &Store, _: &Project| {
            tries.set(tries.get() + 1);
            assert_eq!(tries.get(), 1, "tried without end");
            None
        };
        retry_round(&ctx, || now_ms() + HOUR, unwritable).await;
        assert_eq!(tries.get(), 1);
        assert_eq!(ctx.backup_sem.available_permits(), DB_BACKUP_MAX_CONCURRENT);
    }

    /// Nothing else prunes there: no backup is made.
    #[tokio::test]
    async fn at_the_cap_what_can_go_goes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "p", Store::MAX_DB_BACKUPS_PER_PROJECT);
        let ctx = ctx(dir.path(), &store);
        let p = store.get_project("p").unwrap().unwrap();
        assert!(begin_or_prune(&ctx, &p, begin).await.is_none());
        assert!(begin_or_prune(&ctx, &p, begin).await.is_some());
    }

    /// They fail again at once (nothing to back up is deployed), and by this clock aren't due again.
    #[tokio::test]
    async fn a_round_ends_and_gives_its_permit_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        project(&store, "never-tried", 0);
        project(&store, "p", 1);
        project(&store, "q", 1);
        let ctx = ctx(dir.path(), &store);
        let round = retry_round(&ctx, || now_ms() + HOUR * 3 / 4, begin);
        tokio::time::timeout(Duration::from_secs(20), round)
            .await
            .expect("a round without end");
        let failed = |id| {
            let all = store.list_db_backups(id).unwrap();
            assert!(all.iter().all(|b| b.status == BackupStatus::Failed));
            all.len()
        };
        assert_eq!((failed("never-tried"), failed("p"), failed("q")), (0, 2, 2));
        assert_eq!(ctx.backup_sem.available_permits(), DB_BACKUP_MAX_CONCURRENT);
    }
}
