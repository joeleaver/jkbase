//! The part lists an index copy names, and the listing check of every part it lists
//! (docs/cold-storage-tier-design.md, "What is backed up"; `jkbase_backup::part_list` for the
//! format). A million-object index names a million parts and none of this holds them all:
//! they are sorted by file id into a scratch file once ([`Plan::new`]), then walked in that
//! order a page at a time ([`Plan::step`]), the order the provider lists them in.
//!
//! - **Nightly lists are sent once and named again** (design decision 1). The engine keeps
//!   each list's file and entry count and points its members at it
//!   (`jkbase_objectstore::PartListRow`). A list still at least half live is named as is; one
//!   under half live is forgotten and its live parts go into new lists with the parts in no
//!   list yet, so dead entries never hold more than about as many old files again as live
//!   ones. A list is recorded only after its upload returned, so the engine never names one
//!   that didn't reach the provider; one later found missing is forgotten
//!   ([`super::copy_job`]) and its parts listed again.
//! - **Hourly copies name the nightly lists too** (decided): a nightly list is locked 30 days,
//!   which outlives a 2-day hourly copy, just as the parts are. The parts in no recorded list
//!   (sent since the last nightly copy that listed them) go into the hourly copy's own new
//!   lists, in the hourly bucket, never recorded, never named by another copy.
//! - **Every part listed is checked at the provider first, by listing**: its exact version,
//!   at its sealed size, in the nightly bucket where every part lives. A nightly copy lists
//!   every part it names, kept lists' members included, so it checks them all; an hourly copy
//!   only the parts its own lists hold, as a recorded list's members were checked before it
//!   was. A part the provider doesn't hold is unnamed in the engine
//!   (`ObjectStore::lost_parts`) and the copy fails: nothing is named on a guess, and the next
//!   send pass sends it again. A listing that leaves a part out isn't enough to call it lost:
//!   each such part is asked for by itself first, and one the provider then holds is listed as
//!   usual. A copy asks for at most [`CONFIRMS`]: past that it ends there, what it confirmed
//!   lost sent again and the rest left to the next copy. Dead entries of a kept list are not checked again: they were
//!   checked before the list was recorded, and every copy since has named that list, so the
//!   keeper kept them.

use super::worker::Scratch;
use crate::offsite::files_send::sent_segment;
use anyhow::{Context, Result, bail};
use jkbase_backup::record::encoding_from_name;
use jkbase_backup::{FileRef, FileRole, Sender};
use jkbase_control::store::CopySchedule;
use jkbase_objectstore::{
    BackupCopyReader, ObjectStore, PartListRow, PartsByFile, SentSegment, ViewPart,
};
use jkbase_pace::ReadLimit;
use jkbase_seal::{DataKey, ObjectId};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::time::Instant;

/// Parts a copy asks the provider for one by one after a listing left them out: a `HEAD` each,
/// about half a minute's worth. A bucket that lost more is repaired over several copies, and a
/// listing that is wrong can't cost a request per part of a million-object project.
pub(crate) const CONFIRMS: usize = 10_000;

/// The file `sent` describes, as a record names it, under its own key from `key`. Refused
/// unless it validates as a record entry: the engine's rows are ours, but a row a bug
/// damaged must fail the copy, not ship.
pub(crate) fn file_ref(key: &DataKey, sent: &SentSegment, role: FileRole) -> Result<FileRef> {
    let id = ObjectId::from_hex(&sent.file_id)
        .with_context(|| format!("sent file id {:?}", sent.file_id))?;
    let encoding = encoding_from_name(&sent.encoding)
        .with_context(|| format!("sent file {} encoding {:?}", sent.file_id, sent.encoding))?;
    let f = FileRef {
        id,
        version_id: sent.version_id.clone(),
        role,
        sealed_size: sent.sealed_size,
        sealed_sha256: sent.sealed_sha256.clone(),
        inner_size: sent.inner_size,
        encoding,
        data_size: sent.data_size,
        data_sha256: sent.data_sha256.clone(),
        key: key.object_key(&id),
    };
    f.validate()
        .with_context(|| format!("sent file {}", sent.file_id))?;
    Ok(f)
}

/// What a copy's lists came to.
#[derive(Debug, Default)]
pub(crate) struct Lists {
    /// Recorded nightly lists the record names as they are, in the nightly bucket.
    pub(crate) kept: Vec<FileRef>,
    /// Lists this copy sent, in its own bucket.
    pub(crate) written: Vec<FileRef>,
    /// Nightly lists forgotten as under half live.
    pub(crate) compacted: u64,
    /// Parts checked at the provider by this copy.
    pub(crate) checked: u64,
}

/// A copy's lists in the making: decided once from the staged copy, then walked across as
/// many rounds as the time budget needs. Owns its scratch file, open only while it walks: a
/// copy waiting for its next turn holds no database.
pub(crate) struct Plan {
    scratch: Scratch,
    /// Recorded lists named as they are: their members aren't listed again.
    kept: HashSet<String>,
    /// Where the walk resumes: the last file id done.
    cursor: Option<String>,
    done: bool,
    /// Parts waiting for a list, and their `(segment, file id)`.
    entries: Vec<FileRef>,
    members: Vec<(String, String)>,
    pub(crate) lists: Lists,
    /// Parts found missing at the provider, all unnamed in the engine.
    pub(crate) lost: u64,
    /// Those of them the engine still named, so queued to be sent again.
    pub(crate) requeued: u64,
    /// Parts asked for one by one so far, and whether more needed it than [`CONFIRMS`] allows:
    /// the walk ended there and the copy must fail.
    confirmed: usize,
    gave_up: bool,
}

/// What [`Plan::step`] needs beside the plan.
pub(crate) struct StepCtx<'a> {
    pub(crate) store: &'a ObjectStore,
    pub(crate) key: &'a DataKey,
    /// Where parts live, and are checked.
    pub(crate) nightly: &'a Sender,
    /// Where this copy's lists go.
    pub(crate) out: &'a Sender,
    pub(crate) schedule: CopySchedule,
    pub(crate) max_entries: usize,
    pub(crate) page: usize,
    /// [`CONFIRMS`], smaller in tests.
    pub(crate) confirms: usize,
}

impl Plan {
    /// Sort the staged copy at `staged` by file id into a scratch file at `order_path`, and
    /// decide which recorded lists are named as they are (module docs). Nightly: those at
    /// least half live; the rest are forgotten first, so a crash after leaves their parts
    /// unlisted, never misnamed. Hourly: every recorded list a part points at, its members
    /// left out of the walk. Local work only, no faster than `limit`, which is also waited for here
    /// for the walk to come; the copy is closed again before returning.
    pub(crate) async fn new(
        store: &ObjectStore,
        staged: &Path,
        order_path: PathBuf,
        key: &DataKey,
        schedule: CopySchedule,
        limit: &ReadLimit,
    ) -> Result<Self> {
        let rows: HashMap<String, PartListRow> = store.part_lists().await?.into_iter().collect();
        let skip: HashSet<String> = match schedule {
            CopySchedule::Nightly => HashSet::new(),
            CopySchedule::Hourly => rows.keys().cloned().collect(),
        };
        let scratch = Scratch(order_path.clone());
        let staged = staged.to_path_buf();
        let (paced, _wanted) = limit.while_wanted();
        let live = tokio::task::spawn_blocking(move || {
            let copy = BackupCopyReader::open_scratch(&staged)?;
            let (_, live) = copy.order_by_file(&order_path, &skip, &paced)?;
            Ok::<_, jkbase_objectstore::ObjectError>(live)
        })
        .await
        .context("copy reader task")??;
        // The walk reads it once, a page a step: too little each to wait for apart.
        limit
            .take(tokio::fs::metadata(&scratch.0).await?.len())
            .await;
        let named = |id: &String, row: &PartListRow| {
            let n = live.get(id).copied().unwrap_or(0);
            n > 0 && (schedule == CopySchedule::Hourly || n.saturating_mul(2) >= row.entries)
        };
        let (kept, gone): (Vec<_>, Vec<_>) = rows.iter().partition(|(id, row)| named(id, row));
        let mut lists = Lists::default();
        if schedule == CopySchedule::Nightly {
            let gone: Vec<String> = gone.into_iter().map(|(id, _)| id.clone()).collect();
            if !gone.is_empty() {
                store.forget_part_lists(&gone).await?;
            }
            lists.compacted = gone.iter().filter(|id| live.contains_key(*id)).count() as u64;
        }
        for (_, row) in &kept {
            lists
                .kept
                .push(file_ref(key, &row.sent, FileRole::PartList)?);
        }
        Ok(Self {
            scratch,
            kept: kept.into_iter().map(|(id, _)| id.clone()).collect(),
            cursor: None,
            done: false,
            entries: Vec::new(),
            members: Vec::new(),
            lists,
            lost: 0,
            requeued: 0,
            confirmed: 0,
            gave_up: false,
        })
    }

    pub(crate) fn done(&self) -> bool {
        self.done
    }

    /// Walk on from where the last step stopped: at least one page, then more until
    /// `deadline`. Each page is checked by listing, its lost parts unnamed, the rest queued
    /// for a list (unless a kept list holds them), and full lists sent. Stops only between
    /// pages, where every list sent is recorded.
    /// The scratch file is open only meanwhile. An error ends the copy.
    pub(crate) async fn step(&mut self, cx: &StepCtx<'_>, deadline: Instant) -> Result<()> {
        let path = self.scratch.0.clone();
        let order = tokio::task::spawn_blocking(move || PartsByFile::open(&path))
            .await
            .context("scratch reader task")??;
        let order = Arc::new(order);
        self.walk(cx, &order, deadline).await?;
        // Closing writes: off the async thread.
        tokio::task::spawn_blocking(move || drop(order))
            .await
            .context("scratch reader task")?;
        if self.gave_up && self.lost == 0 {
            bail!(
                "the bucket's listing leaves out parts it holds: more than {} asked for one by one",
                cx.confirms
            );
        }
        Ok(())
    }

    async fn walk(
        &mut self,
        cx: &StepCtx<'_>,
        order: &Arc<PartsByFile>,
        deadline: Instant,
    ) -> Result<()> {
        while !self.done {
            let (order, after, n) = (order.clone(), self.cursor.clone(), cx.page);
            let page = tokio::task::spawn_blocking(move || order.page(after.as_deref(), n))
                .await
                .context("scratch reader task")??;
            let Some(last) = page.last() else {
                self.flush(cx).await?;
                self.done = true;
                break;
            };
            self.cursor = Some(last.sent.file_id.clone());
            self.check_page(cx, page).await?;
            if self.gave_up {
                // Lost parts fail the copy whatever the rest of the walk would find.
                self.done = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }

    async fn check_page(&mut self, cx: &StepCtx<'_>, page: Vec<ViewPart>) -> Result<()> {
        let refs = page
            .iter()
            .map(|p| file_ref(cx.key, &p.sent, FileRole::Part))
            .collect::<Result<Vec<_>>>()?;
        let mut unlisted: Vec<FileRef> = cx
            .nightly
            .check_listed(&refs)
            .await?
            .into_iter()
            .cloned()
            .collect();
        // Neither lost nor listed: more than this copy may ask for.
        let left = cx.confirms.saturating_sub(self.confirmed);
        let unasked = unlisted.split_off(left.min(unlisted.len()));
        self.gave_up = !unasked.is_empty();
        self.confirmed += unlisted.len();
        let unasked: HashSet<ObjectId> = unasked.into_iter().map(|f| f.id).collect();
        let missing: HashSet<ObjectId> = cx
            .nightly
            .check_present(&unlisted)
            .await?
            .into_iter()
            .map(|f| f.id)
            .collect();
        self.lists.checked += refs.len() as u64;
        let mut lost = Vec::new();
        for (p, f) in page.into_iter().zip(refs) {
            if missing.contains(&f.id) {
                lost.push((p.segment, p.sent.file_id));
            } else if unasked.contains(&f.id) {
                continue;
            } else if !p.sent.list.as_ref().is_some_and(|l| self.kept.contains(l)) {
                self.members.push((p.segment, p.sent.file_id));
                self.entries.push(f);
                if self.entries.len() >= cx.max_entries {
                    self.flush(cx).await?;
                }
            }
        }
        if !lost.is_empty() {
            self.lost += lost.len() as u64;
            self.requeued += cx
                .store
                .lost_parts(&lost)
                .await
                .context("unnaming lost parts")?;
        }
        Ok(())
    }

    /// Send the waiting parts as one list; a nightly one is recorded once it is off-host.
    async fn flush(&mut self, cx: &StepCtx<'_>) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut self.entries);
        let members = std::mem::take(&mut self.members);
        let n = entries.len() as u64;
        let list = cx
            .out
            .send_part_list(cx.key, entries)
            .await
            .context("sending a part list")?;
        if cx.schedule == CopySchedule::Nightly {
            let row = PartListRow {
                sent: sent_segment(&list),
                entries: n,
            };
            cx.store
                .record_part_list(&row, members)
                .await
                .context("recording a part list")?;
        }
        self.lists.written.push(list);
        Ok(())
    }
}
