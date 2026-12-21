//! One index copy, from its snapshot to its catalogue row, carried across rounds
//! ([`super::files_copy`] for when and whose; module docs there for the steps). A copy is
//! bounded in time per round, not in size: a project of a million objects checks and lists
//! its parts over as many rounds as it takes, keeping its staged index, its sorted parts and
//! every list it sent, and never starts again from nothing.
//!
//! - **Stops only at safe points**: between pages of the walk, or before the final step. No
//!   record is written until the final step, which runs whole: index, listing check, record,
//!   row.
//! - **Nothing named on a guess.** Parts are checked as they are listed
//!   ([`super::part_lists`]); the final step checks the index and every list the record
//!   names, by listing, at their exact versions and sizes. The index is sent once more if
//!   missing; a missing list is forgotten, so the next copy lists its parts again. A lost
//!   part, or anything still missing, ends the copy with no record and no catalogue row.

use super::config::INDEX_PREFIX;
use super::files_copy::CopyCtx;
use super::now_unix;
use super::part_lists::{Plan, StepCtx};
use super::worker::Scratch;
use anyhow::{Context, Result, bail};
use jkbase_backup::{CopyRecord, FileRef, FileRole, ItemId, Sender};
use jkbase_control::store::{CopySchedule, SentObject};
use jkbase_objectstore::{BackupView, ObjectStore};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::path::Path;
use std::time::Instant;
use tracing::{error, info};

/// Parts the provider lost: the copy that found them failed, and their versions wait to be
/// sent again. Carried as the error, so the round counts them.
#[derive(Debug)]
pub(crate) struct LostParts(pub(crate) u64);

impl std::fmt::Display for LostParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} parts the engine named are not at the provider; unnamed and queued to send again",
            self.0
        )
    }
}

impl std::error::Error for LostParts {}

/// A copy under way. Dropping it removes its scratch files; what it sent and recorded stays.
pub(crate) struct CopyJob {
    /// The incarnation the copy is of: a project recreated since gets none of it.
    pub(crate) generation: String,
    pub(crate) item: ItemId,
    pub(crate) schedule: CopySchedule,
    taken_unix: u64,
    view: BackupView,
    staged: Scratch,
    plan: Plan,
}

impl CopyJob {
    /// Steps 1 and 2's start: snapshot what is off-host into a staged file in the work dir,
    /// and sort its parts. Local work only.
    pub(crate) async fn start(
        ctx: CopyCtx<'_>,
        store: &ObjectStore,
        item: ItemId,
        generation: &str,
        key: &DataKey,
        schedule: CopySchedule,
    ) -> Result<Self> {
        ctx.sender(schedule)?;
        let taken_unix = now_unix();
        let base = format!("{INDEX_PREFIX}{}", ObjectId::random().to_hex());
        let path = ctx.work_dir.join(format!("{base}.redb"));
        let staged = Scratch(path.clone());
        let view = store
            .backup_snapshot(&path)
            .await
            .context("writing the index copy")?;
        let order = ctx.work_dir.join(format!("{base}.order.redb"));
        let plan = Plan::new(store, &path, order, key, schedule).await?;
        Ok(Self {
            generation: generation.to_string(),
            item,
            schedule,
            taken_unix,
            view,
            staged,
            plan,
        })
    }

    /// Carry on until `deadline`: the walk (at least a page, unless it is done), then, if it
    /// is done and time is left, or it was done already, the final step. `Ok(true)` once the
    /// copy is recorded; `Ok(false)` at a safe point, to resume next round.
    pub(crate) async fn resume(
        &mut self,
        ctx: CopyCtx<'_>,
        store: &ObjectStore,
        key: &DataKey,
        deadline: Instant,
    ) -> Result<bool> {
        let out = ctx.sender(self.schedule)?;
        let was_done = self.plan.done();
        if !was_done {
            let cx = StepCtx {
                store,
                key,
                nightly: ctx.nightly,
                out,
                schedule: self.schedule,
                max_entries: ctx.list_entries,
                page: ctx.page,
                confirms: ctx.confirms,
            };
            self.plan.step(&cx, deadline).await?;
            if !self.plan.done() || Instant::now() >= deadline {
                return Ok(false);
            }
        }
        if self.plan.lost > 0 {
            error!(item = %self.item, lost = self.plan.lost,
                "off-host index copy found parts missing at the provider; they are sent again");
            return Err(LostParts(self.plan.lost).into());
        }
        self.finish(ctx, store, key, out).await?;
        Ok(true)
    }

    /// Parts checked at the provider so far.
    #[cfg(test)]
    pub(crate) fn checked(&self) -> u64 {
        self.plan.lists.checked
    }

    /// Steps 3-5: the index, the listing check of it and every list, the record, its row.
    async fn finish(
        &mut self,
        ctx: CopyCtx<'_>,
        store: &ObjectStore,
        key: &DataKey,
        out: &Sender,
    ) -> Result<()> {
        let mut main = send_main(out, key, &self.staged.0).await?;
        let lists = &self.plan.lists;
        // Nightly: everything is in the nightly bucket. Hourly: the kept lists are there, the
        // index and new lists in the hourly one.
        let (here, there): (Vec<FileRef>, &[FileRef]) = match self.schedule {
            CopySchedule::Nightly => (
                lists.kept.iter().chain(&lists.written).cloned().collect(),
                &[],
            ),
            CopySchedule::Hourly => (lists.written.clone(), &lists.kept),
        };
        if !out
            .check_listed(std::slice::from_ref(&main))
            .await?
            .is_empty()
        {
            main = send_main(out, key, &self.staged.0).await?;
            if !out
                .check_listed(std::slice::from_ref(&main))
                .await?
                .is_empty()
            {
                bail!("the provider doesn't hold the index it just accepted");
            }
        }
        let mut missing: Vec<String> = Vec::new();
        for (sender, files) in [(out, here.as_slice()), (ctx.nightly, there)] {
            let gone = sender.check_listed(files).await?;
            missing.extend(gone.into_iter().map(|f| f.id.to_hex()));
        }
        if !missing.is_empty() {
            // Recorded lists only (an hourly copy's own aren't): their parts go into new ones.
            store.forget_part_lists(&missing).await?;
            bail!(
                "{} part lists are not at the provider as sent",
                missing.len()
            );
        }
        let files: Vec<FileRef> = std::iter::once(main)
            .chain(lists.kept.iter().cloned())
            .chain(lists.written.iter().cloned())
            .collect();
        let (seq, schedule) = (self.view.seq, self.schedule);
        let record = CopyRecord::new_files(
            self.item,
            seq,
            record_schedule(schedule),
            self.taken_unix,
            files,
        );
        let (name, put) = out.send_record(&record).await?;
        ctx.control.record_files_copy(
            &self.item,
            SentObject {
                name,
                version_id: put.version_id,
            },
            self.taken_unix,
            seq,
            schedule,
        )?;
        store.record_backup_copied(self.view.copy_seq).await?;
        info!(item = %self.item, schedule = ?schedule, seq, checked = lists.checked,
            lists_kept = lists.kept.len(), lists_sent = lists.written.len(),
            lists_compacted = lists.compacted,
            not_backed_up = self.view.not_backed_up_count, "index copied off-host");
        Ok(())
    }
}

/// Send the staged index as `Main`.
async fn send_main(sender: &Sender, key: &DataKey, path: &Path) -> Result<FileRef> {
    sender
        .send_file(key, path, Encoding::Zstd, FileRole::Main)
        .await
        .context("sending the index")
}

fn record_schedule(s: CopySchedule) -> jkbase_backup::CopySchedule {
    match s {
        CopySchedule::Nightly => jkbase_backup::CopySchedule::Nightly,
        CopySchedule::Hourly => jkbase_backup::CopySchedule::Hourly,
    }
}
