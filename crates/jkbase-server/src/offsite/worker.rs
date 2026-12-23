//! One round of off-host backups: database copies, local object-store files, retire notes,
//! then the control store.
//! Design: docs/cold-storage-tier-design.md, "What is backed up" and "Encryption and keys".
//!
//! - **Order in each round** (P0-OFF-1): files first, then a copy record naming exactly the
//!   versions the provider confirmed holding, then the control store last. A copy without a
//!   record doesn't exist; a record whose catalogue row isn't off-host yet is still a copy.
//! - **No key is used before it is safe** (P0-KEY-1): a project's data key seals nothing sent
//!   away until a control-store copy holding its wrapped form is off-host. A pending key makes
//!   the round send the control store first and confirm only the keys that copy held.
//! - **The incarnation is the one the data came from** (P0-KEY-2, P0-CAT-2): every call carries
//!   the project generation and DB incarnation read before the local tar was taken; a project
//!   deleted or recreated since gets no key, no item and no copy, and a database dropped since
//!   gets no item and no copy.
//! - **A retire note follows the item's last record.** Rounds run one at a time on one thread,
//!   and notes go after the round's copies, so a note is never overtaken by a record for its
//!   item (the keeper ignores, and alerts on, a note with copies still arriving).
//! - **Failures never touch local backups**: they are logged, and the next night's local
//!   backup is offered again.
//! - **Local files go after the database copies** ([`super::files_send`]): their passes are
//!   bounded, but a round over many projects is long, and a database copy is due now. A data
//!   key a files pass minted or found pending makes the round end with the control store,
//!   which confirms it for the next round.
//! - **Index copies follow the files** ([`super::files_copy`]), so a round's copies name what
//!   its passes sent, and go before retire notes and the control store. A nightly copy's
//!   catalogue row makes the nightly control store due; an hourly one's goes in the hourly
//!   control-store copy.
//! - **The hourly control store** (`[hourly]` only) is a version of the same fixed name in
//!   the hourly bucket, at most about hourly and only when its snapshot's bytes changed. It
//!   confirms no data key: a key is safe only once a copy that is kept 30 days holds it.
//! - **No project goes without a nightly index copy in silence** ([`super::late_copies`]): each
//!   round starts by noting whose first is due and logging an error for each two days late,
//!   whatever then keeps the round from sending.
//! - **Nor do files that wait, or a limit reached** ([`super::waiting_files`], [`report_limits`]):
//!   said at the same point of the round, the first about daily, the second once a crossing.
//! - **Nothing goes to a bucket whose lock is wrong** or can't be read ([`check_lock`]): each is
//!   checked before the first round, and before each round until it passes. Without the nightly
//!   bucket a round sends nothing (hourly copies name files in it) and keeps its database
//!   copies for the next; without the hourly one only the hourly copies wait.

use super::FilesSource;
use super::config::{HOURLY_LOCK_DAYS, NIGHTLY_LOCK_DAYS, SNAPSHOT_PREFIX, Setup, check_lock};
use super::copy_job::catalogue_file;
use super::files_copy::{CopyCtx, CopyState, copy_round};
use super::files_send::{FilesCtx, FilesState, SendLimits, files_round};
use super::late_copies::{LateCopy, LateReports, REPORT_EVERY_SECS, late_copies, note_due};
use super::queue::Queue;
use super::waiting_files::WaitingReports;
use crate::slow_remote::keys::MoverKeys;
use anyhow::{Context, Result, bail};
use jkbase_backup::{CopyRecord, FileRole, ItemKind, RetireNote};
use jkbase_control::store::{
    DataKeyState, LimitLevel, LimitNotice, SentObject, Store, is_to_come, stamp_snapshot,
};
use jkbase_seal::{Encoding, ObjectId};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Copies a day per database (one nightly, one on demand), and per tenant that many per live
/// database: sent copies are locked for 30 days and nobody can undo that.
pub(crate) const DB_COPIES_PER_DAY: usize = 2;
/// The control store goes off-host at least this often, changed or not.
pub(crate) const CONTROL_STORE_EVERY_SECS: u64 = 24 * 60 * 60;
/// The hourly control store goes at most this often (rounds wake every 15 minutes).
const HOURLY_CONTROL_STORE_EVERY: Duration = Duration::from_secs(55 * 60);

/// A completed local database backup to copy off-host.
#[derive(Debug, Clone)]
pub(crate) struct DbCopy {
    pub(crate) project_id: String,
    /// The local backup it is of.
    pub(crate) backup_id: String,
    /// Read before the tar was taken (P0-KEY-2).
    pub(crate) generation: String,
    /// The database's incarnation, read with `generation` (P0-CAT-2).
    pub(crate) db_incarnation: String,
    pub(crate) tar: PathBuf,
    /// Of the tar as the database gave it, hex: one that reads otherwise by now isn't sent.
    pub(crate) tar_sha256: String,
    pub(crate) taken_unix: u64,
}

pub(crate) struct Worker {
    setup: Setup,
    store: Store,
    /// Something reached the provider that the last control-store copy doesn't describe.
    dirty: bool,
    files: FilesSource,
    files_state: FilesState,
    copy_state: CopyState,
    late: LateReports,
    waiting: WaitingReports,
    /// When the ledger's expired rows were last dropped.
    pruned_unix: Option<u64>,
    /// When the hourly control store last went, and the SHA-256 of what it sent.
    hourly_sent: Option<(Instant, [u8; 32])>,
    /// The bucket's Object Lock was found as it must be.
    nightly_locked: bool,
    hourly_locked: bool,
    /// Database copies no round could send yet: one a project, newest wins, as in the job's queue.
    held: Arc<Queue>,
}

pub(crate) fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Log each limit transition not logged yet, then mark it: a crash in between logs it twice.
/// Returns them. The owner is an id the server minted, never a name a tenant chose.
pub(super) fn report_limits(store: &Store) -> Result<Vec<LimitNotice>> {
    let (keys, notices): (Vec<_>, Vec<_>) = store.backup_alerts()?.into_iter().unzip();
    if keys.is_empty() {
        return Ok(notices);
    }
    for n in &notices {
        let (used, limit) = (n.used, n.limit);
        match n.to {
            LimitLevel::Full => error!(owner = ?n.owner, at = n.at, used_bytes = used.bytes,
                limit_bytes = limit.bytes, used_files = used.files, limit_files = limit.files,
                "off-host backups: an owner's limit is reached; its new and changed files are NOT backed up until room frees or it is raised"),
            LimitLevel::Warn if n.from == LimitLevel::Ok => error!(owner = ?n.owner, at = n.at,
                used_bytes = used.bytes, limit_bytes = limit.bytes, used_files = used.files,
                limit_files = limit.files,
                "off-host backups: an owner has used 80% of its limit; at 100% its files stop being backed up"),
            _ => info!(owner = ?n.owner, at = n.at, from = ?n.from, to = ?n.to,
                "off-host backups: an owner's use of its limit went down a level"),
        }
    }
    store.backup_alerted(&keys)?;
    Ok(notices)
}

/// Removes a snapshot however its send ends.
pub(super) struct Scratch(pub(super) PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Worker {
    pub(crate) fn new(setup: Setup, store: Store, files: FilesSource) -> Self {
        Self {
            setup,
            store,
            dirty: false,
            files,
            files_state: FilesState::default(),
            copy_state: CopyState::default(),
            late: LateReports::default(),
            waiting: WaitingReports::default(),
            pruned_unix: None,
            hourly_sent: None,
            nightly_locked: false,
            hourly_locked: false,
            held: Queue::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn keys(&self) -> &std::sync::Arc<super::keys::BackupKeys> {
        &self.setup.keys
    }

    /// One round: `jobs`, then local files, then index copies, then retire notes, then the
    /// control store if anything was sent, a data key waits for it, it is due, or an earlier
    /// round's final copy failed; then the hourly control store, if configured and due.
    pub(crate) async fn round(&mut self, jobs: Vec<DbCopy>) {
        for job in jobs {
            self.held.offer(job);
        }
        let now = now_unix();
        self.report_late(now).await;
        if let Some(svc) = self.files.get() {
            self.waiting.report(&self.store, svc, now).await;
        }
        self.tend_ledger(now);
        self.check_locks().await;
        if let Some(svc) = self.files.get() {
            svc.backups_stopped(!self.nightly_locked);
        }
        if !self.nightly_locked {
            return;
        }
        for job in self.held.drain() {
            match self.send_db_copy(&job).await {
                Ok(true) => self.dirty = true,
                Ok(false) => {}
                Err(e) => {
                    warn!(project = %job.project_id, error = %format!("{e:#}"),
                        "off-host database copy failed; the next local backup is offered again");
                    self.doubt(&job, &e);
                }
            }
        }
        self.send_files().await;
        self.send_copies().await;
        match self.send_retire_notes().await {
            Ok(0) => {}
            Ok(_) => self.dirty = true,
            Err(e) => {
                warn!(error = %format!("{e:#}"), "sending retire notes failed; retried next round")
            }
        }
        let due = match self.store.control_store_sent_unix() {
            Ok(Some(t)) => {
                let now = now_unix();
                self.control_copy_bad_since(t)
                    || self.store.control_copy_missing().unwrap_or(false)
                    || is_to_come(t, now)
                    || now.saturating_sub(t) >= CONTROL_STORE_EVERY_SECS
            }
            Ok(None) => true,
            Err(e) => {
                warn!(error = %e, "reading the control-store backup clock failed");
                true
            }
        };
        if (self.dirty || due)
            && let Err(e) = self.send_control_store().await
        {
            warn!(error = %format!("{e:#}"), "off-host control-store copy failed; retried next round");
        }
        if let Err(e) = self.send_hourly_control_store().await {
            warn!(error = %format!("{e:#}"), "hourly control-store copy failed; retried next round");
        }
    }

    /// Note whose first index copy is due and report the late ones, about once a day each
    /// (module docs). Returns those reported.
    async fn report_late(&mut self, now: u64) -> Vec<LateCopy> {
        if let Some(svc) = self.files.get()
            && let Err(e) = note_due(&self.store, svc).await
        {
            warn!(error = %format!("{e:#}"), "off-host index copies: couldn't note which are due");
        }
        match late_copies(&self.store, now) {
            Ok(late) => self.late.report(late, now),
            Err(e) => {
                error!(error = %format!("{e:#}"), "off-host index copies: can't tell which are late");
                Vec::new()
            }
        }
    }

    /// Tell the operator of each owner's limit crossed since the last round, whatever then keeps
    /// this one from sending, and about daily drop what no longer counts.
    fn tend_ledger(&mut self, now: u64) {
        if let Err(e) = report_limits(&self.store) {
            error!(error = %format!("{e:#}"), "off-host backups: can't tell whose limit is reached");
        }
        if self
            .pruned_unix
            .is_some_and(|t| now.abs_diff(t) < REPORT_EVERY_SECS)
        {
            return;
        }
        match self.store.prune_backup_ledger(now) {
            Ok(_) => self.pruned_unix = Some(now),
            Err(e) => warn!(error = %format!("{e:#}"),
                "off-host backups: dropping expired ledger rows failed; retried next round"),
        }
    }

    /// Whether the keeper found a control-store copy bad since one was last `sent`.
    fn control_copy_bad_since(&self, sent: u64) -> bool {
        self.store.keeper_state().is_ok_and(|k| {
            k.control_bad_unix
                .is_some_and(|bad| bad > sent && !is_to_come(bad, now_unix()))
        })
    }

    /// Check each bucket not yet found locked as it must be (module docs).
    async fn check_locks(&mut self) {
        if !self.nightly_locked {
            match check_lock(&self.setup.sender, NIGHTLY_LOCK_DAYS).await {
                Ok(()) => self.nightly_locked = true,
                Err(e) => error!(error = %format!("{e:#}"),
                    "off-host backups: the nightly bucket's lock check failed; nothing is sent until it passes"),
            }
        }
        if let Some(hourly) = &self.setup.hourly
            && !self.hourly_locked
        {
            match check_lock(hourly, HOURLY_LOCK_DAYS).await {
                Ok(()) => self.hourly_locked = true,
                Err(e) => error!(error = %format!("{e:#}"),
                    "off-host backups: the hourly bucket's lock check failed; no hourly copies until it passes"),
            }
        }
    }

    /// One round of index copies, if boot has handed over the object-store service.
    async fn send_copies(&mut self) {
        let Some(svc) = self.files.get().cloned() else {
            return;
        };
        let ctx = CopyCtx::new(
            &self.store,
            &self.setup.sender,
            self.setup.hourly.as_ref().filter(|_| self.hourly_locked),
            &self.setup.work_dir,
        );
        let keys = MoverKeys::of(&self.setup.keys);
        match copy_round(ctx, keys, &svc, &mut self.copy_state).await {
            Ok(r) if r.keys_pending || r.nightly > 0 => self.dirty = true,
            Ok(_) => {}
            Err(e) => {
                warn!(error = %format!("{e:#}"), "off-host index copies: round failed; retried next round")
            }
        }
    }

    /// Send the control store to the hourly bucket, if there is one whose lock is right, it is due, and its
    /// snapshot differs from the last one sent there (module docs).
    pub(crate) async fn send_hourly_control_store(&mut self) -> Result<()> {
        let Some(hourly) = self.setup.hourly.as_ref().filter(|_| self.hourly_locked) else {
            return Ok(());
        };
        if self
            .hourly_sent
            .is_some_and(|(t, _)| t.elapsed() < HOURLY_CONTROL_STORE_EVERY)
        {
            return Ok(());
        }
        let path = self.setup.work_dir.join(format!(
            "{SNAPSHOT_PREFIX}{}.redb",
            ObjectId::random().to_hex()
        ));
        let scratch = Scratch(path.clone());
        let store = self.store.clone();
        let taken = now_unix();
        let hash = tokio::task::spawn_blocking(move || -> Result<[u8; 32]> {
            store.snapshot_to(&path)?;
            let mut h = Sha256::new();
            std::io::copy(&mut std::fs::File::open(&path)?, &mut h)?;
            Ok(h.finalize().into())
        })
        .await
        .context("snapshot task")??;
        if self.hourly_sent.is_some_and(|(_, h)| h == hash) {
            self.hourly_sent = Some((Instant::now(), hash));
            return Ok(());
        }
        let snapshot = scratch.0.clone();
        tokio::task::spawn_blocking(move || stamp_snapshot(&snapshot, taken))
            .await
            .context("snapshot stamp task")??;
        let put = hourly.send_control_store(&scratch.0).await?;
        drop(scratch);
        self.hourly_sent = Some((Instant::now(), hash));
        info!(version = %put.version_id, size = put.size, "control store copied to the hourly bucket");
        Ok(())
    }

    /// One round of local files, if boot has handed over the object-store service.
    async fn send_files(&mut self) {
        let Some(svc) = self.files.get().cloned() else {
            return;
        };
        let ctx = FilesCtx {
            control: &self.store,
            sender: &self.setup.sender,
            limits: SendLimits::default(),
        };
        let keys = MoverKeys::of(&self.setup.keys);
        match files_round(ctx, keys, &svc, &mut self.files_state).await {
            // A pending key waits for the copy to confirm it; a moved ledger is what a restore
            // of the control store must not lose (the tail outlives the files' projects).
            Ok(r) if r.keys_pending || r.ledger_changed => self.dirty = true,
            Ok(_) => {}
            Err(e) => {
                warn!(error = %format!("{e:#}"), "off-host files: round failed; retried next round")
            }
        }
    }

    /// Snapshot the control store and send it as a new version of its fixed name; then mark
    /// confirmed the data keys that were pending *before* the snapshot (a key minted during it
    /// stays pending until the next copy).
    pub(crate) async fn send_control_store(&mut self) -> Result<()> {
        let pending = self.store.pending_project_data_keys()?;
        let path = self.setup.work_dir.join(format!(
            "{SNAPSHOT_PREFIX}{}.redb",
            ObjectId::random().to_hex()
        ));
        let scratch = Scratch(path.clone());
        let store = self.store.clone();
        let taken = now_unix();
        tokio::task::spawn_blocking(move || {
            store.snapshot_to(&path)?;
            stamp_snapshot(&path, taken)
        })
        .await
        .context("snapshot task")??;
        let put = self.setup.sender.send_control_store(&scratch.0).await?;
        drop(scratch);
        let confirmed = self.store.confirm_project_data_keys(&pending)?;
        self.store
            .record_control_store_sent(now_unix(), &put.version_id)?;
        self.dirty = false;
        info!(version = %put.version_id, size = put.size, keys_confirmed = confirmed,
            "control store copied off-host");
        Ok(())
    }

    /// If `why` a copy wasn't sent is that its tar read otherwise than it was stored, have the local
    /// backup checked in the next round of `db_backup_check`: one reading is no proof.
    fn doubt(&self, job: &DbCopy, why: &anyhow::Error) {
        let altered = matches!(
            why.downcast_ref::<jkbase_backup::Error>(),
            Some(jkbase_backup::Error::Altered(_))
        );
        if altered && let Err(e) = (self.store).recheck_db_backup(&job.project_id, &job.backup_id) {
            warn!(project = %job.project_id, backup = %job.backup_id, error = %e,
                "a local backup that may be damaged is checked only when it is due");
        }
    }

    /// Copy one database backup. `Ok(false)` if it was skipped (over the daily allowance).
    pub(crate) async fn send_db_copy(&mut self, job: &DbCopy) -> Result<bool> {
        let (pid, generation) = (job.project_id.as_str(), job.generation.as_str());
        // Cheap early refusal for a database dropped since: no key minted, nothing sent. The
        // binding check is `db_backup_item`'s, in one transaction with making the item.
        if !self.store.db_incarnation(pid)?.is_some_and(|i| {
            i.project_generation == generation && i.incarnation == job.db_incarnation
        }) {
            bail!("the database was dropped or replaced since its data was taken");
        }
        let mut state = self.store.ensure_project_data_key(
            pid,
            generation,
            &self.setup.keys.host_key,
            &self.setup.keys.recovery,
        )?;
        if matches!(state, DataKeyState::Pending { .. }) {
            self.send_control_store()
                .await
                .context("sending the control store that confirms the project's new data key")?;
            state = self
                .store
                .project_data_key(pid, generation, &self.setup.keys.host_key)?;
        }
        let Some((_, key)) = state.confirmed() else {
            bail!("the project's data key is not confirmed off-host yet");
        };
        let item = self
            .store
            .db_backup_item(pid, generation, &job.db_incarnation)?;
        if !self.store.may_send_backup_copy(&item, DB_COPIES_PER_DAY)? {
            info!(project = %pid, "off-host database copy skipped: today's copies already sent");
            return Ok(false);
        }
        let send = || {
            self.setup.sender.send_known_file(
                &key,
                &job.tar,
                &job.tar_sha256,
                Encoding::Zstd,
                FileRole::Main,
            )
        };
        let mut file = send().await?;
        // Before a record names it, the provider must hold that exact version: send once more
        // if it doesn't, and give up (no record) if it still doesn't.
        if !self
            .setup
            .sender
            .check_present(std::slice::from_ref(&file))
            .await?
            .is_empty()
        {
            file = send().await?;
            if !self
                .setup
                .sender
                .check_present(std::slice::from_ref(&file))
                .await?
                .is_empty()
            {
                bail!("the provider doesn't hold the file it just accepted");
            }
        }
        // So that a hand restore can open it with the host key.
        let main = catalogue_file(&file);
        let record = CopyRecord::new(item, ItemKind::Database, job.taken_unix, vec![file])
            .owned_by(self.store.backup_item_owner(&item)?);
        let (name, put) = self.setup.sender.send_record(&record).await?;
        self.store.record_db_copy(
            &item,
            SentObject {
                name,
                version_id: put.version_id,
            },
            job.taken_unix,
            main,
        )?;
        info!(project = %pid, item = %item, "database copied off-host");
        Ok(true)
    }

    /// Send a retire note for every retired item whose note isn't off-host. Returns how many.
    pub(crate) async fn send_retire_notes(&mut self) -> Result<usize> {
        let mut sent = 0;
        for item in self.store.pending_retire_notes()? {
            // One bad entry must not hold up every later note: log it and go on.
            let retired = match self.store.get_backup_item(&item)? {
                Some(row) => match row.retired_unix {
                    Some(t) => t,
                    None => {
                        warn!(item = %item, "retire queue names a live item; skipped");
                        continue;
                    }
                },
                None => {
                    warn!(item = %item, "retire queue names an unknown item; skipped");
                    continue;
                }
            };
            let (name, put) = self
                .setup
                .sender
                .send_retire_note(&RetireNote::new(item, retired))
                .await?;
            self.store.record_retire_note_sent(
                &item,
                SentObject {
                    name,
                    version_id: put.version_id,
                },
            )?;
            info!(item = %item, "retire note sent off-host");
            sent += 1;
        }
        Ok(sent)
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
