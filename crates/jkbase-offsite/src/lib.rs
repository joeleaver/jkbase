//! Off-host backups (docs/cold-storage-tier-design.md): managed databases after each local
//! backup, apps' data disks whose owners turned that on, and the control store at least nightly, sealed and sent to an S3 bucket the host
//! can write but not delete from.
//!
//! The job runs on its own OS thread with its own single-threaded runtime, at the lowest CPU
//! and I/O priority ([`priority`]), in lanes side by side ([`lanes`]) that together read this
//! server's disk no faster than one set rate ([`config`]), a frozen data disk apart: it never competes with tenants' requests
//! for the server's runtime, and leaves the disk to them. Only what they may wait for, a store's
//! commit above all, runs at normal priority ([`priority::Normal`]). Database copies reach it through a
//! [`queue`] with one slot per project, newest wins, so no tenant can crowd out another's copies;
//! the local backup is never held up or failed by anything off-host.

mod config;
mod control_copy;
mod copy_job;
mod copy_turns;
pub mod db_backup_store;
mod db_backup_tar;
pub mod db_retention;
#[cfg(test)]
mod disk_allowance_tests;
pub mod disk_answers;
pub mod disk_copy;
#[cfg(test)]
mod disk_lanes_tests;
mod disk_limits;
#[cfg(test)]
mod disk_mail_tests;
mod disk_read;
mod disk_round;
// Without the tests, only what `restore_disk::rig` takes of it is used.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code))]
mod disk_stand_in;
mod files_copy;
#[cfg(test)]
mod files_ledger_tests;
mod files_resolve;
mod files_round;
pub(crate) mod files_send;
pub mod keys;
mod lanes;
mod late_copies;
#[cfg(any(test, feature = "test-support"))]
pub mod one_round;
mod part_lists;
mod queue;
pub mod restore;
pub mod restore_control;
pub mod restore_db;
pub mod restore_disk;
mod send_group;
mod send_pass;
mod send_version;
#[cfg(test)]
mod unread_tests;
mod waiting_files;
mod warm;
mod watch;
mod worker;

use anyhow::{Context, Result};
use jkbase_control::api::BackupBoard;
use jkbase_control::store::Store;
use jkbase_pace::priority;
use jkbase_storage::files_ledger;
use jkbase_storage::objectstore_service::ObjectStoreService;
use keys::BackupKeys;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tracing::{info, warn};
pub use worker::{DbCopy, now_unix};

/// How often each lane wakes with nothing asked of it: local files, index copies, retire notes and
/// a due control store go then.
const TICK: Duration = Duration::from_secs(15 * 60);

/// A handle to the running job. Cloning shares it.
#[derive(Clone)]
pub struct Offsite {
    queue: Arc<queue::Queue>,
    keys: Arc<BackupKeys>,
    files: FilesSource,
    board: Arc<BackupBoard>,
    disks: Arc<disk_round::DiskSource>,
    /// The config offers backups of apps' data disks.
    offers_disks: bool,
}

/// The object-store service whose projects' files the job sends, once boot has built it (it
/// is built after the job starts, with the job's keys).
pub type FilesSource = Arc<OnceLock<Arc<ObjectStoreService>>>;

impl Offsite {
    /// Hand a completed local database backup to the job. Never blocks, never fails the caller;
    /// replaces a copy of the same project still waiting.
    pub fn offer_db_copy(&self, copy: DbCopy) {
        self.queue.offer(copy);
    }

    /// The keys the job seals with, for `AppState.backup_keys`: the same `Arc`, so the slow-tier
    /// mover wraps data keys exactly as the job does and the host key stays a single copy.
    pub fn keys(&self) -> &Arc<BackupKeys> {
        &self.keys
    }

    /// Where the watch puts how the backups stand, for `AppState.backup_board`.
    pub fn board(&self) -> &Arc<BackupBoard> {
        &self.board
    }

    /// Whether the config offers backups of apps' data disks. A mail VM's needs no offer.
    pub fn offers_disks(&self) -> bool {
        self.offers_disks
    }

    /// Start copying data disks, whose devices are `devices`: mail VMs', and apps' if the config offers
    /// that. The answer is whether it does, and so whether owners may be shown it. To be called once
    /// the VMs of the run
    /// before are adopted. Only the first call counts.
    pub fn serve_disks(&self, devices: Arc<dyn disk_copy::Devices>) -> bool {
        self.disks.set(devices);
        self.offers_disks
    }

    /// Start sending `svc`'s projects' local files from the next round on. Only the first
    /// call counts: one service per process.
    pub fn serve_files(&self, svc: Arc<ObjectStoreService>) {
        svc.backups_on();
        let _ = self.files.set(svc);
    }
}

/// Start off-host backups if `--backup-config` is set; `None` (and nothing changes) if not.
/// A config that doesn't check out stops the boot.
pub fn start(config: Option<&Path>, domain: &str, store: &Store) -> Result<Option<Offsite>> {
    let Some(path) = config else {
        return Ok(None);
    };
    let (worker, watch, offsite) = assemble(config::load(path, domain)?, store);
    watch::start(watch)?;
    std::thread::Builder::new()
        .name("offsite-backup".into())
        .spawn(move || run(worker))
        .context("starting the off-host backup thread")?;
    info!(config = %path.display(), "off-host backups on");
    Ok(Some(offsite))
}

/// The worker, the watch and their handle from one loaded [`config::Setup`]: worker and handle hold
/// the same keys, so the host key is loaded once and `AppState.backup_keys` wraps exactly as the
/// job does.
fn assemble(mut setup: config::Setup, store: &Store) -> (worker::Worker, watch::Watch, Offsite) {
    let keys = setup.keys.clone();
    let files = FilesSource::default();
    let reports = std::mem::take(&mut setup.reports);
    let board = Arc::new(BackupBoard::new(reports.watch_token_sha256));
    let offered = setup.offer_disk_backups;
    let worker = worker::Worker::new(setup, store.clone(), files.clone());
    let queue = worker.queue().clone();
    let disks = worker.disk_source.clone();
    (
        worker,
        watch::Watch::new(reports, store.clone(), files.clone(), board.clone()).with_disks(offered),
        Offsite {
            queue,
            keys,
            files,
            board,
            disks,
            offers_disks: offered,
        },
    )
}

fn run(worker: worker::Worker) {
    if let Err(e) = priority::lower_this_thread() {
        warn!(error = %e, "couldn't lower the off-host backup thread's priority");
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        // Each of the five lanes may hold one a while, waiting for the read limit, and two to seal a
        // stream.
        .max_blocking_threads(12)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "off-host backups stopped: no runtime");
            return;
        }
    };
    rt.block_on(worker.run());
}
