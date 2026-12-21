//! Index copies (docs/cold-storage-tier-design.md, "What is backed up" and "The life of a
//! copy"): what makes a project's sent files restorable. The files are already off-host
//! ([`super::files_send`]); a copy is the index naming them, the part lists naming the files,
//! and a record naming both.
//!
//! Per project, under its write gate (a delete's drain ends the copy at once, before its
//! record):
//!
//! 1. The engine writes a copy holding only what is off-host (`backup_snapshot`) into a
//!    private staging file in the work dir, removed however the copy ends.
//! 2. Its parts get lists ([`part_lists`]), each part checked at the provider first. Nightly
//!    lists are recorded in the engine once sent; hourly ones are the copy's own.
//! 3. The index goes as the record's `Main`, sealed with the project's confirmed data key.
//! 4. Listing check: the provider must hold the index and every list at their exact versions
//!    and sizes (the parts were checked in step 2). The index is sent once more if missing;
//!    a missing nightly list is forgotten, so the next copy lists its parts again. Anything
//!    still missing ends the copy with no record and no catalogue row.
//! 5. The record ([`CopyRecord::new_files`]), sealed to the keeper and recovery keys, then
//!    its catalogue row, then the engine learns what is copied (`record_backup_copied`).
//!
//! The control store goes last, after the round ([`super::worker`]). A crash anywhere leaves
//! nothing named that isn't off-host: a list is recorded only after its upload, a record is
//! written only after the check, and a row only after its record.
//!
//! **Which bucket.** Nightly copies go to the nightly bucket, kept and checked by the keeper.
//! Hourly copies, only with an `[hourly]` section, put their record, index and lists in the
//! hourly bucket (Standard, 2-day lock). Parts always live in the nightly bucket: an hourly
//! copy names them there, and lives a fraction of the 30 days they are locked for.
//!
//! **When.** A nightly copy once about every day, whatever changed; an hourly one about every
//! hour, only if the engine's copy sequence moved since the last copy of either kind (a named
//! version, a write, a delete). Both are bounded per item and per tenant
//! ([`FILES_COPIES_PER_DAY`]), so no tenant's churn buys more copies. A round is bounded in
//! time and resumes at the project after the last it reached.
//!
//! **Hostile tenants.** The index's bytes are the tenant's: it is sealed, never opened here
//! beyond the engine's own reader of a copy it just wrote. Remote names are random
//! (`o/<ObjectId>`), never a segment or project id.

use super::config::INDEX_PREFIX;
use super::now_unix;
use super::part_lists::{self, Lists, Parts};
use super::worker::Scratch;
use crate::objectstore_service::ObjectStoreService;
use crate::slow_remote::keys::{self, MoverKeys};
use anyhow::{Context, Result, bail};
use jkbase_backup::part_list::MAX_ENTRIES;
use jkbase_backup::{CopyRecord, FileRef, FileRole, ItemId, ItemKind, Sender};
use jkbase_control::store::{CopySchedule, SentObject, Store};
use jkbase_objectstore::ObjectStore;
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::path::Path;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// What a project's Files item is called in its catalogue.
pub(crate) const FILES_ITEM: &str = "objects";
/// A nightly copy is due this long after the last: a day, less a tick's slack so a copy
/// taken a little late doesn't push every later one back a round.
const NIGHTLY_EVERY_SECS: u64 = 24 * 60 * 60 - 30 * 60;
/// An hourly copy is due this long after the last copy of either kind.
const HOURLY_EVERY_SECS: u64 = 60 * 60 - 5 * 60;
/// Copies a day per Files item, and per tenant that many per live item: one nightly, about
/// 24 hourly, and slack.
pub(crate) const FILES_COPIES_PER_DAY: usize = 27;
/// Longest one round's copies take, all projects together.
const ROUND_WALL: Duration = Duration::from_secs(30 * 60);

/// What a copy round needs.
#[derive(Clone, Copy)]
pub(crate) struct CopyCtx<'a> {
    pub(crate) control: &'a Store,
    /// The nightly bucket's: nightly copies, and every part.
    pub(crate) nightly: &'a Sender,
    /// The `[hourly]` bucket's, if configured; none, no hourly copies.
    pub(crate) hourly: Option<&'a Sender>,
    pub(crate) work_dir: &'a Path,
    /// Entries per part list: [`MAX_ENTRIES`], smaller in tests.
    pub(crate) list_entries: usize,
}

impl<'a> CopyCtx<'a> {
    pub(crate) fn new(
        control: &'a Store,
        nightly: &'a Sender,
        hourly: Option<&'a Sender>,
        work_dir: &'a Path,
    ) -> Self {
        Self {
            control,
            nightly,
            hourly,
            work_dir,
            list_entries: MAX_ENTRIES,
        }
    }

    fn sender(&self, schedule: CopySchedule) -> Result<&'a Sender> {
        match schedule {
            CopySchedule::Nightly => Ok(self.nightly),
            CopySchedule::Hourly => self.hourly.context("no hourly bucket"),
        }
    }
}

/// Where the next round starts.
#[derive(Debug, Default)]
pub(crate) struct CopyState {
    after: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyRoundReport {
    pub(crate) nightly: u64,
    pub(crate) hourly: u64,
    pub(crate) failed: u64,
    /// A project's data key is pending: the round's control-store copy must confirm it.
    pub(crate) keys_pending: bool,
}

/// How one project's turn went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Gone, deleting, not due, over its allowance, or cut by a delete.
    Skipped,
    KeyPending,
    Copied(CopySchedule),
}

/// One round over every project, resuming after the last one the previous round reached.
pub(crate) async fn copy_round(
    ctx: CopyCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    state: &mut CopyState,
) -> Result<CopyRoundReport> {
    let mut ids: Vec<String> = ctx
        .control
        .list_projects()?
        .into_iter()
        .map(|p| p.id)
        .collect();
    ids.sort_unstable();
    let start = state
        .after
        .as_ref()
        .map_or(0, |a| ids.partition_point(|id| id <= a));
    let n = start.min(ids.len());
    ids.rotate_left(n);
    let began = Instant::now();
    let mut report = CopyRoundReport::default();
    for pid in ids {
        if began.elapsed() >= ROUND_WALL {
            return Ok(report);
        }
        match project_copy(ctx, keys, svc, &pid).await {
            Ok(Outcome::Copied(CopySchedule::Nightly)) => report.nightly += 1,
            Ok(Outcome::Copied(CopySchedule::Hourly)) => report.hourly += 1,
            Ok(Outcome::KeyPending) => report.keys_pending = true,
            Ok(Outcome::Skipped) => {}
            Err(e) => {
                report.failed += 1;
                warn!(project = %pid, error = %format!("{e:#}"),
                    "off-host index copy failed; retried next round");
            }
        }
        state.after = Some(pid);
    }
    state.after = None;
    Ok(report)
}

/// `pid`'s copy, if one is due, under its write gate.
pub(crate) async fn project_copy(
    ctx: CopyCtx<'_>,
    keys: MoverKeys<'_>,
    svc: &ObjectStoreService,
    pid: &str,
) -> Result<Outcome> {
    let Some(gate) = svc.gates().try_enter(pid) else {
        return Ok(Outcome::Skipped);
    };
    // Under the gate: the generation as of now, before any data is taken (P0-KEY-2).
    let Some(generation) = ctx.control.project_generation(pid)? else {
        return Ok(Outcome::Skipped);
    };
    let Some(store) = svc.pass_store(pid).await? else {
        return Ok(Outcome::Skipped);
    };
    let out = async {
        let Some(key) = keys::sealing_key(ctx.control, pid, &generation, keys)? else {
            return Ok(Outcome::KeyPending);
        };
        let item = ctx
            .control
            .backup_item(pid, &generation, ItemKind::Files, FILES_ITEM)?;
        let Some(schedule) = due(ctx, &store, &item).await? else {
            return Ok(Outcome::Skipped);
        };
        if !ctx
            .control
            .may_send_backup_copy(&item, FILES_COPIES_PER_DAY)?
        {
            info!(project = %pid, "off-host index copy skipped: today's copies already sent");
            return Ok(Outcome::Skipped);
        }
        tokio::select! {
            biased;
            // Dropped at an await: never between a record and its row, which has none.
            _ = gate.draining() => Ok(Outcome::Skipped),
            r = copy(ctx, &store, &item, &key, schedule) => r.map(|()| Outcome::Copied(schedule)),
        }
    }
    .await;
    svc.close_store(store).await;
    out
}

/// Which copy of `item` is due now, if any (module docs, "When").
async fn due(ctx: CopyCtx<'_>, store: &ObjectStore, item: &ItemId) -> Result<Option<CopySchedule>> {
    let now = now_unix();
    let older = |c: Option<jkbase_control::store::BackupCopy>, secs: u64| {
        c.is_none_or(|c| now.saturating_sub(c.taken_unix) >= secs)
    };
    let nightly = ctx
        .control
        .latest_backup_copy(item, Some(CopySchedule::Nightly))?;
    if older(nightly, NIGHTLY_EVERY_SECS) {
        return Ok(Some(CopySchedule::Nightly));
    }
    if ctx.hourly.is_none() {
        return Ok(None);
    }
    let (seq, copied) = store.backup_copy_seq().await?;
    if copied == Some(seq) {
        return Ok(None);
    }
    let latest = ctx.control.latest_backup_copy(item, None)?;
    Ok(older(latest, HOURLY_EVERY_SECS).then_some(CopySchedule::Hourly))
}

/// One copy of `store` for `item` (module docs, steps 1-5).
pub(crate) async fn copy(
    ctx: CopyCtx<'_>,
    store: &ObjectStore,
    item: &ItemId,
    key: &DataKey,
    schedule: CopySchedule,
) -> Result<()> {
    let sender = ctx.sender(schedule)?;
    let taken_unix = now_unix();
    let staged = ctx.work_dir.join(format!(
        "{INDEX_PREFIX}{}.redb",
        ObjectId::random().to_hex()
    ));
    let scratch = Scratch(staged.clone());
    let view = store
        .backup_snapshot(&staged)
        .await
        .context("writing the index copy")?;
    // Read before the copy is sealed: opening it rewrites its header.
    let parts = Parts::open(&staged).await?;
    let lists = match schedule {
        CopySchedule::Nightly => {
            part_lists::nightly(store, &parts, key, ctx.nightly, ctx.list_entries).await?
        }
        CopySchedule::Hourly => {
            part_lists::hourly(&parts, key, ctx.nightly, sender, ctx.list_entries).await?
        }
    };
    drop(parts);
    let main = send_main(sender, key, &scratch.0).await?;
    drop(scratch);
    check_lists(store, sender, schedule, &lists).await?;
    let files: Vec<FileRef> = std::iter::once(main).chain(lists.named).collect();
    let record = CopyRecord::new_files(
        *item,
        view.seq,
        record_schedule(schedule),
        taken_unix,
        files,
    );
    let (name, put) = sender.send_record(&record).await?;
    ctx.control.record_files_copy(
        item,
        SentObject {
            name,
            version_id: put.version_id,
        },
        taken_unix,
        view.seq,
        schedule,
    )?;
    store.record_backup_copied(view.copy_seq).await?;
    info!(item = %item, schedule = ?schedule, seq = view.seq, parts = lists.parts,
        lists_sent = lists.written, lists_compacted = lists.compacted,
        not_backed_up = view.not_backed_up_count, "index copied off-host");
    Ok(())
}

/// Send the staged index as `Main`, once more if the provider then doesn't hold it.
async fn send_main(sender: &Sender, key: &DataKey, path: &Path) -> Result<FileRef> {
    let send = || sender.send_file(key, path, Encoding::Zstd, FileRole::Main);
    for _ in 0..2 {
        let f = send().await.context("sending the index")?;
        if sender
            .check_present(std::slice::from_ref(&f))
            .await?
            .is_empty()
        {
            return Ok(f);
        }
    }
    bail!("the provider doesn't hold the index it just accepted");
}

/// Step 4 for the lists: all at the provider, or the copy ends. A missing nightly list is
/// forgotten first, so its parts go into a new one next time.
async fn check_lists(
    store: &ObjectStore,
    sender: &Sender,
    schedule: CopySchedule,
    lists: &Lists,
) -> Result<()> {
    let missing: Vec<String> = sender
        .check_present(&lists.named)
        .await?
        .into_iter()
        .map(|f| f.id.to_hex())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if schedule == CopySchedule::Nightly {
        store.forget_part_lists(&missing).await?;
    }
    bail!(
        "{} part lists are not at the provider as sent",
        missing.len()
    );
}

fn record_schedule(s: CopySchedule) -> jkbase_backup::CopySchedule {
    match s {
        CopySchedule::Nightly => jkbase_backup::CopySchedule::Nightly,
        CopySchedule::Hourly => jkbase_backup::CopySchedule::Hourly,
    }
}

#[cfg(test)]
#[path = "files_copy_tests.rs"]
mod tests;
