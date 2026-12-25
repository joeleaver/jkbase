//! On-box, real Firecracker: a database op whose wake turns out to be a DEPLOY reaches the database
//! at once. A project without an allocation (a new server, a reaped orphan) is woken by
//! `handle_deploy`, which rotates the splice secret; an op that had read it before the wake was
//! refused by the agent with a 404 (the 2026-12-21 restore rehearsal).
//!
//! Runs like `orphan_allocs_onbox` (same environment, same bridge), as
//! `<test-bin> --ignored --nocapture db_ops_reach_a_vm_their_wake_deployed_onbox`.

use crate::db_backup_store::BackupStore;
use crate::db_ops::{DbBackupCtx, DbQueryCtx, do_db_query, run_db_backup};
use crate::db_restore::run_db_restore;
use crate::log_shipper::LogShipper;
use crate::platform::PlatformState;
use crate::rootfs_cas;
use crate::tap::{run_cmd, teardown_tap};
use crate::vm_runtime::reap_firecracker;
use jkbase_control::api::DbQueryOp;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{
    BackupStatus, Project, ProjectState, RestoreStart, RestoreStatus, Store,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

const PROJECT: &str = "dbwake";

/// End the VM and forget it, its allocation included: the next wake is a deploy.
async fn forget_vm(platform: &Arc<Mutex<PlatformState>>, routing: &jkbase_proxy::RoutingTable) {
    jkbase_common::routing::drop_vm_routes(&mut *routing.write().await, PROJECT);
    let mut plat = platform.lock().await;
    if let Some(mut vm) = plat.vms.remove(PROJECT) {
        vm.stop().await.unwrap();
    }
    let _ = reap_firecracker(PROJECT).await;
    if let Some(token) = plat.disk_tokens.remove(PROJECT) {
        let (disk, lease) = (plat.data_disk.clone(), plat.lease.clone());
        crate::data_disk::release_data_disk(&disk, &lease, PROJECT, token).await;
    }
    let _ = plat.data_disk.detach(PROJECT).await;
    plat.vm_states.remove(PROJECT);
    if let Some(a) = plat.store.get_vm_allocation(PROJECT).unwrap() {
        let _ = teardown_tap(&a.tap_device).await;
        plat.store.remove_vm_allocation(PROJECT).unwrap();
    }
}

/// `data_dir` as a server that deployed the project leaves it.
fn deployed(data_dir: &Path, baselayers: &Path, rootfs: &Path) -> (Store, PathBuf) {
    let live = data_dir.join("hosting").join(PROJECT).join("live");
    std::fs::create_dir_all(live.join("_database")).unwrap();
    std::fs::write(
        live.join("_database.json"),
        r#"{"engine":"rhypedb","schema":"schema.rhype","rules":null}"#,
    )
    .unwrap();
    std::fs::write(
        live.join("_database/schema.rhype"),
        "type User {\n    name: String\n}\n",
    )
    .unwrap();
    for d in ["content-images", "run", "snapshots", "logs", "base-rootfs"] {
        std::fs::create_dir_all(data_dir.join(d)).unwrap();
    }
    std::os::unix::fs::symlink(baselayers, data_dir.join("baselayers")).unwrap();
    let cas = rootfs_cas::blob_path(&data_dir.join("base-rootfs"), &"b".repeat(64));
    std::os::unix::fs::symlink(rootfs, &cas).unwrap();
    let store = Store::open(&data_dir.join("control.redb")).unwrap();
    store
        .create_project(&Project {
            id: PROJECT.into(),
            name: PROJECT.into(),
            tenant_id: Some("t".into()),
            current_version: Some(1),
            state: ProjectState::Active,
            vm_ip: None,
            domains: Vec::new(),
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
    store.mint_db_splice_secret(PROJECT).unwrap();
    store.mint_db_admin_token(PROJECT).unwrap();
    (store, cas)
}

#[tokio::test]
#[ignore = "on-box: needs KVM + root + baselayers + verity rootfs (JKB_ROOTFS)"]
async fn db_ops_reach_a_vm_their_wake_deployed_onbox() {
    let var = |k: &str| std::env::var(k).ok().map(PathBuf::from);
    let (Some(fc_data), Some(fc_release), Some(baselayers), Some(rootfs)) = (
        var("JKB_DATA"),
        var("JKB_FC_RELEASE"),
        var("JKB_BASELAYERS"),
        var("JKB_ROOTFS"),
    ) else {
        eprintln!("skip: set JKB_DATA, JKB_FC_RELEASE, JKB_BASELAYERS, JKB_ROOTFS");
        return;
    };
    let _trace = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::io::stderr)
            .finish(),
    );
    let bridge = ["link", "add", "name", "jkbr0", "type", "bridge"];
    let made_bridge = !Path::new("/sys/class/net/jkbr0").exists();
    if made_bridge {
        run_cmd("ip", &bridge).await.unwrap();
        run_cmd("ip", &["addr", "add", "172.16.0.1/24", "dev", "jkbr0"])
            .await
            .unwrap();
        run_cmd("ip", &["link", "set", "jkbr0", "up"])
            .await
            .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path();
    let (store, cas_rootfs) = deployed(data_dir, &baselayers, &rootfs);
    let mut plat = PlatformState::for_test(data_dir, store.clone());
    plat.firecracker_bin = fc_release.join("firecracker-v1.15.1-x86_64");
    plat.kernel_path = [
        fc_data.join("vmlinux.bin"),
        fc_data.join("vmlinux-6.12.92.bin"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .expect("no guest kernel in JKB_DATA");
    plat.base_rootfs_path = cas_rootfs;
    plat.base_rootfs_hash = "b".repeat(64);
    let platform = Arc::new(Mutex::new(plat));
    let routing: jkbase_proxy::RoutingTable = Default::default();
    let logs = data_dir.join("logs");
    let ctx = DbBackupCtx {
        platform: platform.clone(),
        routing: routing.clone(),
        domains: Default::default(),
        shipper: LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json")),
        store: store.clone(),
        backups: Arc::new(BackupStore::new(data_dir)),
        backup_sem: Arc::new(tokio::sync::Semaphore::new(1)),
        offsite: None,
        relays: jkbase_proxy::db_relay::DbRelayRegistry::new(),
    };
    let query = DbQueryCtx {
        platform: platform.clone(),
        routing: routing.clone(),
        domains: Default::default(),
        shipper: ctx.shipper.clone(),
        store: store.clone(),
        relays: jkbase_proxy::db_relay::DbRelayRegistry::new(),
        rewriting: Default::default(),
    };

    // Each op's own wake deploys the project. No panics until the VM is gone.
    let row = store.create_db_backup_auto(PROJECT, "t").unwrap();
    run_db_backup(ctx.clone(), PROJECT.into(), row.backup_id.clone()).await;
    let backup = store.get_db_backup(PROJECT, &row.backup_id).unwrap();
    forget_vm(&platform, &routing).await;

    let schema = do_db_query(query.clone(), PROJECT.into(), DbQueryOp::Schema).await;
    let schema = schema.map(|r| r.status);
    forget_vm(&platform, &routing).await;

    let rewrite = do_db_query(query, PROJECT.into(), DbQueryOp::RewriteCovers).await;
    let rewrite = rewrite.map(|r| r.status);
    forget_vm(&platform, &routing).await;

    if let Ok(RestoreStart::Started(r)) = store.begin_db_restore(PROJECT, "t", &row.backup_id) {
        run_db_restore(ctx, PROJECT.into(), r).await;
    }
    let restore = store.last_db_restore(PROJECT).unwrap();
    forget_vm(&platform, &routing).await;
    if made_bridge {
        let _ = run_cmd("ip", &["link", "del", "jkbr0"]).await;
    }

    eprintln!(
        "[dbwake] backup={backup:?}\n[dbwake] schema={schema:?}\n[dbwake] rewrite={rewrite:?}\n[dbwake] restore={restore:?}"
    );
    assert_eq!(backup.unwrap().status, BackupStatus::Complete);
    assert_eq!(schema.unwrap(), 200);
    assert_eq!(rewrite.unwrap(), 200);
    let restore = restore.unwrap();
    assert_eq!(restore.status, RestoreStatus::Done, "{:?}", restore.reason);
    println!("PASS: every database op reached the VM its own wake deployed");
}
