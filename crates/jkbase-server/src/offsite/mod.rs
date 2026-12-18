//! Off-host backups (docs/cold-storage-tier-design.md): managed databases after each local
//! backup, and the control store at least nightly, sealed and sent to an S3 bucket the host
//! can write but not delete from.
//!
//! The job runs on its own OS thread with its own single-threaded runtime, at the lowest CPU
//! and I/O priority ([`priority`]), one round at a time: it never competes with tenants'
//! requests for the server's runtime, and rounds never overlap. Work reaches it through a
//! bounded queue; a full queue drops the copy (logged) and the next night's backup is offered
//! again: the local backup is never held up or failed by anything off-host.

mod config;
mod priority;
mod worker;

use anyhow::{Context, Result};
use jkbase_control::store::Store;
use std::path::Path;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};
pub(crate) use worker::{DbCopy, now_unix};

/// Database copies waiting for the job; beyond this they are dropped until the next night.
const QUEUE: usize = 64;
/// How often the job wakes with nothing queued: retire notes and a due control store go then.
const TICK: Duration = Duration::from_secs(15 * 60);

/// A handle to the running job. Cloning shares it.
#[derive(Clone)]
pub(crate) struct Offsite {
    tx: mpsc::Sender<DbCopy>,
}

impl Offsite {
    /// Hand a completed local database backup to the job. Never blocks, never fails the caller.
    pub(crate) fn offer_db_copy(&self, copy: DbCopy) {
        if let Err(e) = self.tx.try_send(copy) {
            let project = match &e {
                mpsc::error::TrySendError::Full(c) | mpsc::error::TrySendError::Closed(c) => {
                    c.project_id.clone()
                }
            };
            warn!(project = %project, "off-host backup queue unavailable; this copy is skipped");
        }
    }
}

/// Start off-host backups if `--backup-config` is set; `None` (and nothing changes) if not.
/// A config that doesn't check out stops the boot.
pub(crate) fn start(config: Option<&Path>, domain: &str, store: &Store) -> Result<Option<Offsite>> {
    let Some(path) = config else {
        return Ok(None);
    };
    let setup = config::load(path, domain)?;
    let (tx, rx) = mpsc::channel(QUEUE);
    let worker = worker::Worker::new(setup, store.clone());
    std::thread::Builder::new()
        .name("offsite-backup".into())
        .spawn(move || run(worker, rx))
        .context("starting the off-host backup thread")?;
    info!(config = %path.display(), "off-host backups on");
    Ok(Some(Offsite { tx }))
}

fn run(mut worker: worker::Worker, mut rx: mpsc::Receiver<DbCopy>) {
    if let Err(e) = priority::lower_this_thread() {
        warn!(error = %e, "couldn't lower the off-host backup thread's priority");
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "off-host backups stopped: no runtime");
            return;
        }
    };
    rt.block_on(async move {
        loop {
            let mut jobs = Vec::new();
            match tokio::time::timeout(TICK, rx.recv()).await {
                Ok(Some(job)) => jobs.push(job),
                Ok(None) => return,
                Err(_) => {}
            }
            while let Ok(job) = rx.try_recv() {
                jobs.push(job);
            }
            worker.round(jobs).await;
        }
    });
}
