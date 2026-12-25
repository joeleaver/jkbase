//! One index copy, from its snapshot to its catalogue row, carried across turns
//! ([`super::files_copy`] for when and whose; module docs there for the steps). A copy is
//! bounded in time per turn, not in size: a project of a million objects checks and lists
//! its parts over as many turns as it takes, keeping its staged index, its sorted parts and
//! every list it sent. Dropped before its end (too old, failed, a restart), it leaves only the
//! nightly lists it recorded, for the next copy to name; everything else is done again.
//!
//! - **Stops only at safe points, between steps**: the snapshot, the sort, each page of the
//!   walk, the index's upload, and the end (listing check, record, row), which runs whole. No
//!   record is written before the end.
//! - **What a turn can't bound is one step.** Each turn takes at least one, and one begun in
//!   time runs on past the deadline: the snapshot and the sort are one redb pass each, and an
//!   upload cut off would only start again from its first byte. They grow with the project's
//!   index alone, which its object quota limits (1,000,000 objects unless an admin raises it).
//!   Measured on an NVMe disk with no network: at that size a 4.3 GB index, 150-240 s for the
//!   snapshot, 24-56 s for the sort, 7-8 min for a whole first copy and 4-5.5 for a repeat; at
//!   100,000 objects 270-540 MB and 8 s in all. Production's hard disks and the upload over a
//!   real network are not measured; nor do these count the read limit
//!   ([`jkbase_pace::ReadLimit`]), which most steps wait for: at 5 MB/s it is what sets their
//!   length, about 200 s for each GB read. Reading the index ahead ([`super::warm`]) runs on past
//!   the deadline too if the copy has a place to wait in; without one it ends there, and the copy
//!   takes no step. The owner pays for a turn that runs far over ([`super::copy_turns`]).
//! - **Nothing named on a guess.** Parts are checked as they are listed
//!   ([`super::part_lists`]); the end checks the index and every list the record
//!   names, by listing, at their exact versions and sizes. The index is sent once more if
//!   missing; a missing list is forgotten, so the next copy lists its parts again. A lost
//!   part, or anything still missing, ends the copy with no record and no catalogue row.

use super::config::INDEX_PREFIX;
use super::files_copy::CopyCtx;
use super::files_send::sent_segment;
use super::now_unix;
use super::part_lists::{Plan, StepCtx};
use super::worker::Scratch;
use anyhow::{Context, Result, bail};
use jkbase_backup::{CopyRecord, FileRef, FileRole, ItemId, Sender};
use jkbase_control::store::{CopyFile, CopySchedule, SentObject};
use jkbase_objectstore::{BackupView, ObjectStore};
use jkbase_seal::{DataKey, Encoding, ObjectId};
use std::path::{Path, PathBuf};
use tokio::time::Instant;
use tracing::{error, info};

/// Parts the provider lost: the copy that found them failed, and their versions wait to be
/// sent again. Carried as the error, so the round counts them.
#[derive(Debug)]
pub(crate) struct LostParts {
    pub(crate) found: u64,
    /// Those the engine still named, now unnamed and queued: what the copy got done.
    pub(crate) requeued: u64,
}

impl std::fmt::Display for LostParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} parts the engine named are not at the provider; unnamed and queued to send again",
            self.found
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
    /// Bytes of the live index read into the page cache before the snapshot; `None` if it wasn't.
    pub(crate) warmed: Option<u64>,
    view: BackupView,
    staged: Scratch,
    /// The parts' walk, once the staged copy is sorted.
    plan: Option<Plan>,
    /// The index at the provider, once sent.
    main: Option<FileRef>,
}

impl CopyJob {
    /// Step 1: snapshot what is off-host into a staged file in the work dir. Local work only.
    pub(crate) async fn start(
        ctx: CopyCtx<'_>,
        store: &ObjectStore,
        item: ItemId,
        generation: &str,
        schedule: CopySchedule,
        warmed: Option<u64>,
    ) -> Result<Self> {
        ctx.sender(schedule)?;
        let taken_unix = now_unix();
        let path = scratch_path(ctx, "redb");
        let staged = Scratch(path.clone());
        let view = store
            .backup_snapshot(&path)
            .await
            .context("writing the index copy")?;
        Ok(Self {
            generation: generation.to_string(),
            item,
            schedule,
            taken_unix,
            warmed,
            view,
            staged,
            plan: None,
            main: None,
        })
    }

    /// The project's files as the snapshot found them, sent or not.
    pub(crate) fn files(&self) -> u64 {
        self.view.live_files
    }

    /// Carry on until `deadline`, at least one step (module docs). `Ok(true)` once the copy is
    /// recorded; `Ok(false)` at a safe point, to resume at a later turn.
    pub(crate) async fn resume(
        &mut self,
        ctx: CopyCtx<'_>,
        store: &ObjectStore,
        key: &DataKey,
        deadline: Instant,
    ) -> Result<bool> {
        let out = ctx.sender(self.schedule)?;
        let mut plan = match self.plan.take() {
            Some(plan) => plan,
            None => {
                let order = scratch_path(ctx, "order.redb");
                let limit = out.read_limit();
                let plan =
                    Plan::new(store, &self.staged.0, order, key, self.schedule, limit).await?;
                if Instant::now() >= deadline {
                    self.plan = Some(plan);
                    return Ok(false);
                }
                plan
            }
        };
        if !plan.done() {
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
            plan.step(&cx, deadline).await?;
            if !plan.done() || Instant::now() >= deadline {
                self.plan = Some(plan);
                return Ok(false);
            }
        }
        if plan.lost > 0 {
            error!(item = %self.item, lost = plan.lost,
                "off-host index copy found parts missing at the provider; they are sent again");
            return Err(LostParts {
                found: plan.lost,
                requeued: plan.requeued,
            }
            .into());
        }
        let main = match self.main.take() {
            Some(main) => main,
            None => {
                let main = send_main(out, key, &self.staged.0).await?;
                if Instant::now() >= deadline {
                    (self.plan, self.main) = (Some(plan), Some(main));
                    return Ok(false);
                }
                main
            }
        };
        self.finish(ctx, store, key, out, &plan, main).await?;
        self.plan = Some(plan);
        Ok(true)
    }

    /// Parts checked at the provider so far.
    #[cfg(test)]
    pub(crate) fn checked(&self) -> u64 {
        self.plan.as_ref().map_or(0, |p| p.lists.checked)
    }

    /// The end, steps 4 and 5: the listing check of the index and every list, the record, its
    /// row.
    async fn finish(
        &self,
        ctx: CopyCtx<'_>,
        store: &ObjectStore,
        key: &DataKey,
        out: &Sender,
        plan: &Plan,
        mut main: FileRef,
    ) -> Result<()> {
        let lists = &plan.lists;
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
        let main_file = catalogue_file(&main);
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
        )
        .owned_by(ctx.control.backup_item_owner(&self.item)?);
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
            Some(main_file),
        )?;
        store.record_backup_copied(self.view.copy_seq).await?;
        info!(item = %self.item, schedule = ?schedule, seq, checked = lists.checked,
            lists_kept = lists.kept.len(), lists_sent = lists.written.len(),
            lists_compacted = lists.compacted,
            not_backed_up = self.view.not_backed_up_count,
            unchecked = self.view.unchecked_files, warmed = ?self.warmed, "index copied off-host");
        Ok(())
    }
}

/// A new scratch file's path in the work dir, under the prefix a restart clears.
fn scratch_path(ctx: CopyCtx<'_>, ext: &str) -> PathBuf {
    let id = ObjectId::random().to_hex();
    ctx.work_dir.join(format!("{INDEX_PREFIX}{id}.{ext}"))
}

/// Send the staged index as `Main`.
async fn send_main(sender: &Sender, key: &DataKey, path: &Path) -> Result<FileRef> {
    sender
        .send_file(key, path, Encoding::Zstd, FileRole::Main)
        .await
        .context("sending the index")
}

/// `f` as the catalogue keeps it: everything but its key.
pub(super) fn catalogue_file(f: &FileRef) -> CopyFile {
    let s = sent_segment(f);
    CopyFile {
        file_id: s.file_id,
        version_id: s.version_id,
        sealed_size: s.sealed_size,
        sealed_sha256: s.sealed_sha256,
        inner_size: s.inner_size,
        encoding: s.encoding,
        data_size: s.data_size,
        data_sha256: s.data_sha256,
    }
}

pub(super) fn record_schedule(s: CopySchedule) -> jkbase_backup::CopySchedule {
    match s {
        CopySchedule::Nightly => jkbase_backup::CopySchedule::Nightly,
        CopySchedule::Hourly => jkbase_backup::CopySchedule::Hourly,
    }
}
