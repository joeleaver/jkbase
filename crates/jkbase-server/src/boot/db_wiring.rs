//! Managed-DB control callbacks: relay revocation, backups/restores and the console DB tools.

use super::Planes;
use crate::db_backup_store;
use crate::db_ops::{
    DB_BACKUP_MAX_CONCURRENT, DbBackupCtx, DbQueryCtx, do_db_query, run_db_backup,
};
use crate::db_restore::{self, run_db_restore};
use jkbase_control::api::AppState;
use jkbase_proxy::db_relay::DbRelayRegistry;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use tracing::{info, warn};

pub(crate) fn wire_db_callbacks(
    state: &mut AppState,
    planes: &Planes,
    data_dir: &Path,
    offsite: Option<crate::offsite::Offsite>,
) -> (Arc<DbRelayRegistry>, DbBackupCtx) {
    // Managed-DB reach-plane live-relay registry — shared with the proxy edge, the idle
    // loop, and the drain. [R5]: the control API force-closes live relays through it when a
    // DB key is revoked or a project is deleted/transferred. Built here (before `state` is
    // sealed into the router) so the revoke callback can reach it.
    let db_relay_registry = jkbase_proxy::db_relay::DbRelayRegistry::new();
    {
        let reg = db_relay_registry.clone();
        state.db_revoke_callback = Some(Arc::new(move |scope| match scope {
            jkbase_control::api::DbRevokeScope::Key(k) => {
                let n = reg.cancel_key(&k);
                if n > 0 {
                    info!(key = %k, count = n, "db key revoked: closed live relays");
                }
            }
            jkbase_control::api::DbRevokeScope::Project(p) => {
                let n = reg.cancel_project(&p);
                if n > 0 {
                    info!(project = %p, count = n, "project teardown: closed live db relays");
                }
            }
        }));
    }

    // Managed-DB backups ([RB*]): the platform-owned blob store + the executor context shared by
    // the on-demand callbacks and the nightly loop. The control API records intent + owner-scopes;
    // execution (VM wake, agent relay, blob store) is server-side here.
    let backups = db_backup_store::BackupStore::new(data_dir);
    if let Err(e) = backups.lock_down() {
        warn!(error = %format!("{e:#}"), "db backups: other users of this machine may be able to read them");
    }
    // Before the API serves: a restore begun from here on is one this process drives.
    match state.store.fail_running_db_restores(db_restore::CUT_OFF) {
        // The line each would have ended with, for whoever looks for one ("managed-db restore").
        Ok(cut_off) => cut_off.iter().for_each(|(project, r)| {
            warn!(%project, backup = %r.backup_id, error = db_restore::CUT_OFF, "managed-db restore failed")
        }),
        Err(e) => warn!(error = %e, "db restores cut off by the restart still show as running"),
    }
    let db_backup_ctx = DbBackupCtx {
        platform: planes.platform.clone(),
        routing: planes.routing.clone(),
        domains: planes.domains.clone(),
        shipper: planes.shipper.clone(),
        store: state.store.clone(),
        backups: Arc::new(backups),
        backup_sem: Arc::new(tokio::sync::Semaphore::new(DB_BACKUP_MAX_CONCURRENT)),
        offsite,
        relays: db_relay_registry.clone(),
    };
    {
        let ctx = db_backup_ctx.clone();
        state.db_backup_callback = Some(Arc::new(move |project_id, backup_id| {
            tokio::spawn(run_db_backup(ctx.clone(), project_id, backup_id));
        }));
    }
    {
        let ctx = db_backup_ctx.clone();
        state.db_restore_callback = Some(Arc::new(move |project_id, row| {
            tokio::spawn(run_db_restore(ctx.clone(), project_id, row));
        }));
    }
    {
        // Console DB tools (query / schema / status / rewrite-covers) — a SYNCHRONOUS proxy (the
        // caller blocks on the result), unlike the fire-and-forget backup/restore callbacks.
        // Captures the wake inputs + store directly, plus the relay registry the rewrite pass
        // holds the DB VM warm through.
        let ctx = DbQueryCtx {
            platform: planes.platform.clone(),
            routing: planes.routing.clone(),
            domains: planes.domains.clone(),
            shipper: planes.shipper.clone(),
            store: state.store.clone(),
            relays: db_relay_registry.clone(),
            rewriting: Arc::new(std::sync::Mutex::new(HashSet::new())),
        };
        let cb: jkbase_control::api::DbQueryCallback = Arc::new(
            move |project_id: String, op: jkbase_control::api::DbQueryOp| {
                let ctx = ctx.clone();
                Box::pin(async move { do_db_query(ctx, project_id, op).await })
            },
        );
        state.db_query_callback = Some(cb);
    }
    (db_relay_registry, db_backup_ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_backup_store::BackupStore;
    use crate::log_shipper::LogShipper;
    use crate::platform::PlatformState;
    use jkbase_control::logstore::LogStore;
    use jkbase_control::store::{
        BackupStatus, DbRestore, Project, ProjectState, RestoreStart, RestoreStatus, Store,
    };
    use std::os::unix::fs::PermissionsExt;

    fn begin(store: &Store) -> DbRestore {
        match store.begin_db_restore("p", "t", "b").unwrap() {
            RestoreStart::Started(row) => row,
            other => panic!("{other:?}"),
        }
    }

    /// What a boot puts right before the API serves, and that a restore asked for then is driven
    /// to an end.
    #[tokio::test]
    async fn a_boot_closes_the_store_and_ends_cut_off_restores() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        let project = Project {
            id: "p".into(),
            name: "p".into(),
            tenant_id: Some("t".into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        };
        store.create_project(&project).unwrap();
        store.create_db_backup("p", "t", "b", "p/b.tar").unwrap();
        store
            .set_db_backup_status("p", "b", BackupStatus::Complete, 1, "")
            .unwrap();
        begin(&store);
        let root = BackupStore::new(dir.path()).root().to_path_buf();
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();

        let logs = LogStore::new(dir.path().join("logs"));
        let platform = PlatformState::for_test(dir.path(), store.clone());
        let planes = Planes {
            platform: Arc::new(tokio::sync::Mutex::new(platform)),
            routing: Default::default(),
            domains: Default::default(),
            shipper: LogShipper::new(logs.clone(), dir.path().join("cursors")),
            own_db: Default::default(),
        };
        let mut state = AppState::new(store.clone(), logs, dir.path().join("hosting"));
        let log = dir.path().join("log");
        {
            let to = Arc::new(std::fs::File::create(&log).unwrap());
            let sub = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(to)
                .finish();
            let _logging = tracing::subscriber::set_default(sub);
            wire_db_callbacks(&mut state, &planes, dir.path(), None);
        }
        let log = std::fs::read_to_string(log).unwrap();
        let line = log
            .lines()
            .find(|l| l.contains("managed-db restore failed"));
        let line = line.expect("no closing line for the restore");
        assert!(line.contains("project=p backup=b"), "{line}");

        let mode = root.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let last = || store.last_db_restore("p").unwrap().unwrap();
        assert_eq!(last().status, RestoreStatus::Failed);
        assert_eq!(last().reason.as_deref(), Some(db_restore::CUT_OFF));

        let row = begin(&store);
        (state.db_restore_callback.unwrap())("p".into(), row);
        while last().status == RestoreStatus::Running {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let reason = last().reason.unwrap();
        assert!(reason.contains("no database deployed"), "{reason}");
    }
}
