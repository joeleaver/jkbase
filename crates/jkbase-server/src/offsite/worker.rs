//! What the off-host backup job sends: database copies, local object-store files, index copies,
//! data disks, retire notes, and the control store, side by side in lanes ([`super::lanes`]).
//! Design: docs/cold-storage-tier-design.md, "What is backed up" and "Encryption and keys".
//!
//! - **Order in each lane** (P0-OFF-1): files first, then a copy record naming exactly the
//!   versions the provider confirmed holding, then the control store last ([`super::control_copy`]),
//!   after whichever lane's records. A copy without a
//!   record doesn't exist; a record whose catalogue row isn't off-host yet is still a copy.
//! - **No key is used before it is safe** (P0-KEY-1): a project's data key seals nothing sent
//!   away until a control-store copy holding its wrapped form is off-host. A pending key makes
//!   the round send the control store first and confirm only the keys that copy held.
//! - **The incarnation is the one the data came from** (P0-KEY-2, P0-CAT-2): every call carries
//!   the project generation and DB incarnation read before the local tar was taken; a project
//!   deleted or recreated since gets no key, no item and no copy, and a database dropped since
//!   gets no item and no copy.
//! - **A retire note follows the item's last record** (the keeper ignores, and alerts on, a note
//!   with copies still arriving). Index copies and notes go one after the other in one lane; a
//!   note for a database or a disk whose copy is on its way in another waits for the pass after it. A copy
//!   can't begin once its item is retired.
//! - **Failures never touch local backups**: they are logged, and the next night's local
//!   backup is offered again.
//! - **A data key a files pass minted or found pending** ([`super::files_send`]) makes the control
//!   store due, which confirms it for the next round of files.
//! - **Index copies name the files sent before them** ([`super::files_copy`]), a project's first
//!   waiting for a round of those, and go before retire notes and the control store. A nightly
//!   copy's catalogue row makes the nightly control store due; an hourly one's goes in the hourly
//!   control-store copy.
//! - **No project goes without a nightly index copy in silence** ([`super::late_copies`]): each
//!   round of copies starts by noting whose first is due and logging an error for each two days late,
//!   whatever then keeps it from sending.
//! - **Nor do files that wait, or a limit reached** ([`super::waiting_files`], [`report_limits`]):
//!   said at the same point of the round, the first about daily, the second once a crossing.
//! - **Nothing goes to a bucket whose lock is wrong** or can't be read ([`check_lock`]): each is
//!   checked before a lane's first round, and before each until it passes. Without the nightly
//!   bucket nothing is sent (hourly copies name files in it) and database copies stay queued;
//!   without the hourly one only the hourly copies wait.

use super::config::{HOURLY_LOCK_DAYS, NIGHTLY_LOCK_DAYS, Setup, check_lock};
use super::copy_job::catalogue_file;
use super::disk_round::DiskSource;
use super::files_copy::{CopyCtx, CopyState, FIRST_WAITS_SECS, copy_round};
use super::files_round::files_round;
use super::files_send::{FilesCtx, FilesState, SendLimits};
use super::late_copies::{LateCopy, LateReports, REPORT_EVERY_SECS, late_copies, note_due};
use super::queue::Queue;
use super::waiting_files::WaitingReports;
use super::{FilesSource, TICK};
use crate::slow_remote::keys::MoverKeys;
use anyhow::{Context, Result, bail};
use jkbase_backup::{CopyRecord, FileRole, ItemId, ItemKind, RetireNote};
use jkbase_control::store::{DataKeyState, LimitLevel, LimitNotice, SentObject, Store};
use jkbase_seal::{DataKey, Encoding};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};
use tracing::{error, info, warn};

/// Copies a day per database (one nightly, one on demand), and per tenant that many per live
/// database: sent copies are locked for 30 days and nobody can undo that.
pub(crate) const DB_COPIES_PER_DAY: usize = 2;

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
    pub(super) setup: Setup,
    pub(super) store: Store,
    /// Something reached the provider that the last control-store copy doesn't describe.
    pub(super) dirty: Cell<bool>,
    files: FilesSource,
    files_state: Mutex<FilesState>,
    /// When the last round that sent a project's files began, for its first index copy
    /// ([`CopyCtx`]).
    files_through: RefCell<HashMap<String, u64>>,
    copy_state: Mutex<CopyState>,
    late: RefCell<LateReports>,
    waiting: Mutex<WaitingReports>,
    /// When the ledger's expired rows were last dropped.
    pruned_unix: Cell<Option<u64>>,
    /// Held while the nightly control store is sent: two lanes may.
    pub(super) sending_control: Mutex<()>,
    /// When the hourly control store last went, and the SHA-256 of what it sent.
    pub(super) hourly_sent: Cell<Option<(Instant, [u8; 32])>>,
    /// The bucket's Object Lock was found as it must be.
    nightly_locked: Cell<bool>,
    pub(super) hourly_locked: Cell<bool>,
    checking_locks: Mutex<()>,
    /// Database copies to send: one a project, newest wins. They wait here while none may go.
    queue: Arc<Queue>,
    /// The devices of disk copies, once there are any.
    pub(super) disk_source: Arc<DiskSource>,
    /// The items a database's and each size of disk's copy are on their way for.
    in_flight: RefCell<HashSet<ItemId>>,
    /// The items whose retire note waits for a row that can't be read, logged once each.
    unread_retired: RefCell<HashSet<ItemId>>,
    /// Something the copies lane should look at now.
    pub(super) copies_wanted: Notify,
    /// [`TICK`], shorter in tests.
    pub(super) tick: Duration,
}

/// Names the item of a copy on its way, until dropped.
pub(super) struct InFlight<'a>(&'a RefCell<HashSet<ItemId>>, ItemId);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().remove(&self.1);
    }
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

/// Removes a snapshot however its send ends, at normal priority ([`jkbase_pace::scratch`]).
pub(super) struct Scratch(pub(super) PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = jkbase_pace::scratch::remove(&self.0);
    }
}

impl Worker {
    pub(crate) fn new(setup: Setup, store: Store, files: FilesSource) -> Self {
        Self {
            setup,
            store,
            dirty: Cell::default(),
            files,
            files_state: Mutex::default(),
            files_through: RefCell::default(),
            copy_state: Mutex::default(),
            late: RefCell::default(),
            waiting: Mutex::default(),
            pruned_unix: Cell::default(),
            sending_control: Mutex::default(),
            hourly_sent: Cell::default(),
            nightly_locked: Cell::default(),
            hourly_locked: Cell::default(),
            checking_locks: Mutex::default(),
            queue: Queue::new(),
            disk_source: Arc::default(),
            in_flight: RefCell::default(),
            unread_retired: RefCell::default(),
            copies_wanted: Notify::new(),
            tick: TICK,
        }
    }

    /// Where database copies are offered.
    pub(super) fn queue(&self) -> &Arc<Queue> {
        &self.queue
    }

    #[cfg(test)]
    pub(super) fn keys(&self) -> &std::sync::Arc<super::keys::BackupKeys> {
        &self.setup.keys
    }

    /// Every lane's work once, one after the other: the queue's database copies and `jobs`, local
    /// files, then what the copies lane does. For tests; the job runs the lanes side by side.
    #[cfg(test)]
    pub(crate) async fn round(&self, jobs: Vec<DbCopy>) {
        for job in jobs {
            self.queue.offer(job);
        }
        if !self.report_and_check().await {
            return;
        }
        self.send_databases().await;
        self.send_files().await;
        self.copies_and_control().await;
    }

    /// Say what is to be said, whatever then keeps anything from being sent, and check the locks.
    /// Whether anything may be sent.
    pub(super) async fn report_and_check(&self) -> bool {
        let now = now_unix();
        self.report_late(now).await;
        if let Some(svc) = self.files.get() {
            let mut waiting = self.waiting.lock().await;
            waiting.report(&self.store, svc, now).await;
        }
        self.tend_ledger(now);
        self.check_locks().await
    }

    /// The database copies waiting, those offered meanwhile included, in [`Queue`]'s order.
    pub(super) async fn send_databases(&self) {
        while let Some(job) = self.queue.take_next() {
            match self.send_db_copy(&job).await {
                Ok(sent) => {
                    self.queue.settled(&job);
                    if sent {
                        self.dirty.set(true);
                    }
                }
                Err(e) => {
                    warn!(project = %job.project_id, error = %format!("{e:#}"),
                        "off-host database copy failed; the next local backup is offered again");
                    self.doubt(&job, &e);
                }
            }
        }
    }

    /// Index copies, then retire notes, then the control store if anything was sent, a data key
    /// waits for it, it is due, or an earlier copy of it failed; then the hourly control store, if
    /// configured and due.
    pub(super) async fn copies_and_control(&self) {
        self.send_copies().await;
        match self.send_retire_notes().await {
            Ok(0) => {}
            Ok(_) => self.dirty.set(true),
            Err(e) => {
                warn!(error = %format!("{e:#}"), "sending retire notes failed; retried next round")
            }
        }
        if (self.dirty.get() || self.control_store_due())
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
    async fn report_late(&self, now: u64) -> Vec<LateCopy> {
        if let Some(svc) = self.files.get()
            && let Err(e) = note_due(&self.store, svc).await
        {
            warn!(error = %format!("{e:#}"), "off-host index copies: couldn't note which are due");
        }
        match late_copies(&self.store, now) {
            Ok(late) => self.late.borrow_mut().report(late, now),
            Err(e) => {
                error!(error = %format!("{e:#}"), "off-host index copies: can't tell which are late");
                Vec::new()
            }
        }
    }

    /// Tell the operator of each owner's limit crossed since the last round, whatever then keeps
    /// this one from sending, and about daily drop what no longer counts.
    fn tend_ledger(&self, now: u64) {
        if let Err(e) = report_limits(&self.store) {
            error!(error = %format!("{e:#}"), "off-host backups: can't tell whose limit is reached");
        }
        if self
            .pruned_unix
            .get()
            .is_some_and(|t| now.abs_diff(t) < REPORT_EVERY_SECS)
        {
            return;
        }
        match self.store.prune_backup_ledger(now) {
            Ok(_) => self.pruned_unix.set(Some(now)),
            Err(e) => warn!(error = %format!("{e:#}"),
                "off-host backups: dropping expired ledger rows failed; retried next round"),
        }
    }

    /// Check each bucket not yet found locked as it must be (module docs). Whether the nightly one
    /// is, without which nothing is sent; owners are shown it as whichever lane found it.
    pub(super) async fn check_locks(&self) -> bool {
        let _one_lane = self.checking_locks.lock().await;
        if !self.nightly_locked.get() {
            match check_lock(&self.setup.sender, NIGHTLY_LOCK_DAYS).await {
                Ok(()) => self.nightly_locked.set(true),
                Err(e) => error!(error = %format!("{e:#}"),
                    "off-host backups: the nightly bucket's lock check failed; nothing is sent until it passes"),
            }
        }
        if let Some(hourly) = &self.setup.hourly
            && !self.hourly_locked.get()
        {
            match check_lock(hourly, HOURLY_LOCK_DAYS).await {
                Ok(()) => self.hourly_locked.set(true),
                Err(e) => error!(error = %format!("{e:#}"),
                    "off-host backups: the hourly bucket's lock check failed; no hourly copies until it passes"),
            }
        }
        let open = self.nightly_locked.get();
        if let Some(svc) = self.files.get() {
            svc.backups_stopped(!open);
        }
        open
    }

    /// One round of index copies, if boot has handed over the object-store service.
    async fn send_copies(&self) {
        let Some(svc) = self.files.get().cloned() else {
            return;
        };
        let hourly = self.setup.hourly.as_ref();
        // As of now: the files lane may end a round meanwhile.
        let files_through = self.files_through.borrow().clone();
        let ctx = CopyCtx {
            files_through: Some(&files_through),
            ..CopyCtx::new(
                &self.store,
                &self.setup.sender,
                hourly.filter(|_| self.hourly_locked.get()),
                &self.setup.work_dir,
            )
        };
        let keys = MoverKeys::of(&self.setup.keys);
        match copy_round(ctx, keys, &svc, &mut *self.copy_state.lock().await).await {
            Ok(r) if r.keys_pending || r.nightly > 0 => self.dirty.set(true),
            Ok(_) => {}
            Err(e) => {
                warn!(error = %format!("{e:#}"), "off-host index copies: round failed; retried next round")
            }
        }
    }

    /// One round of local files, if boot has handed over the object-store service.
    pub(super) async fn send_files(&self) {
        let Some(svc) = self.files.get().cloned() else {
            return;
        };
        let ctx = FilesCtx {
            control: &self.store,
            sender: &self.setup.sender,
            limits: SendLimits::default(),
            file_charge: self.setup.file_charge,
        };
        let keys = MoverKeys::of(&self.setup.keys);
        let began = now_unix();
        match files_round(ctx, keys, &svc, &mut *self.files_state.lock().await).await {
            Ok(r) => {
                // A pending key waits for the copy to confirm it; a moved ledger is what a restore
                // of the control store must not lose (the tail outlives the files' projects).
                if r.keys_pending || r.ledger_changed {
                    self.dirty.set(true);
                }
                // Older ones say nothing: a first copy waits no longer than that anyway.
                let mut through = self.files_through.borrow_mut();
                through.retain(|_, t| began.abs_diff(*t) < FIRST_WAITS_SECS);
                through.extend(r.served.into_iter().map(|pid| (pid, began)));
            }
            Err(e) => {
                warn!(error = %format!("{e:#}"), "off-host files: round failed; retried next round")
            }
        }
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

    /// The project's data key, once it is confirmed off-host: a pending one makes the control store
    /// go first (P0-KEY-1).
    pub(super) async fn sealing_key(&self, pid: &str, generation: &str) -> Result<DataKey> {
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
        Ok(key)
    }

    /// Hold back `item`'s retire note until this is dropped: its copy is on its way.
    pub(super) fn in_flight(&self, item: ItemId) -> InFlight<'_> {
        self.in_flight.borrow_mut().insert(item);
        InFlight(&self.in_flight, item)
    }

    #[cfg(test)]
    pub(super) fn nothing_in_flight(&self) -> bool {
        self.in_flight.borrow().is_empty()
    }

    /// Copy one database backup. `Ok(false)` if it was skipped (over the daily allowance).
    pub(crate) async fn send_db_copy(&self, job: &DbCopy) -> Result<bool> {
        let (pid, generation) = (job.project_id.as_str(), job.generation.as_str());
        // Cheap early refusal for a database dropped since: no key minted, nothing sent. The
        // binding check is `db_backup_item`'s, in one transaction with making the item.
        if !self.store.db_incarnation(pid)?.is_some_and(|i| {
            i.project_generation == generation && i.incarnation == job.db_incarnation
        }) {
            bail!("the database was dropped or replaced since its data was taken");
        }
        let key = self.sealing_key(pid, generation).await?;
        let item = self
            .store
            .db_backup_item(pid, generation, &job.db_incarnation)?;
        // Live a moment ago: its retire note, if it is dropped now, waits for this copy.
        let _until_recorded = self.in_flight(item);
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

    /// Send a retire note for every retired item whose note isn't off-host, but for one a copy is
    /// on its way for: the next pass sends that. One whose row can't be read waits until it can be, and
    /// holds up no other: what isn't known for sure to be deleted keeps its copies. Returns how many.
    pub(crate) async fn send_retire_notes(&self) -> Result<usize> {
        let mut sent = 0;
        for item in self.store.pending_retire_notes()? {
            if self.in_flight.borrow().contains(&item) {
                continue;
            }
            let retired = match self.store.get_backup_item(&item) {
                Ok(Some(row)) => match row.retired_unix {
                    Some(t) => Ok(Some(t)),
                    None => self.store.retire_queued(&item),
                },
                Ok(None) => {
                    warn!(item = %item, "retire queue names an unknown item; skipped");
                    continue;
                }
                Err(e) => Err(e),
            };
            let retired = match retired {
                Ok(Some(t)) => t,
                Ok(None) => {
                    warn!(item = %item, "retire queue named an item that is live, or was never copied");
                    continue;
                }
                Err(e) => {
                    if self.unread_retired.borrow_mut().insert(item) {
                        error!(item = %item, error = %format!("{e:#}"),
                            "a deleted thing's retire note waits: its row can't be read");
                    }
                    continue;
                }
            };
            self.unread_retired.borrow_mut().remove(&item);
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
