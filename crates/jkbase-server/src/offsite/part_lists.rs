//! The part lists an index copy names, and the check that every part it names is off-host
//! (docs/cold-storage-tier-design.md, "What is backed up"; `jkbase_backup::part_list` for the
//! format). Parts are read from the staged copy a page at a time ([`Parts`]): a million-object
//! index names a million parts, and none of this holds them all.
//!
//! - **Nightly lists are sent once and named again** (design decision 1). The engine keeps
//!   each list's file and entry count and points its members at it
//!   (`jkbase_objectstore::PartListRow`). A list still at least half live is named as is; one
//!   under half live is forgotten and its live parts go into new lists with the parts in no
//!   list yet, so dead entries never hold more than about as many old files again as live
//!   ones. A list is recorded only after its upload returned, so the engine never names one
//!   that didn't reach the provider; one later found missing is forgotten
//!   ([`super::files_copy`]) and its parts listed again.
//! - **Hourly lists are the hourly copy's own**: written fresh into the hourly bucket with
//!   the copy, never recorded, never named by another copy. They outlive their 2-day lock by
//!   nothing, and a nightly list (kept or let go by the keeper on the nightly rules) is never
//!   named from a bucket whose copies nobody checks.
//! - **Every part is checked at the provider before a record names it**: its exact version,
//!   at its sealed size, in the nightly bucket where every part lives. A part the engine
//!   holds as sent but the provider doesn't refuses the copy; nothing is named on a guess.
//!   Dead entries of a kept list are not checked again: they were sent and confirmed before
//!   the list was, and every copy since has named that list, so the keeper kept them.

use crate::offsite::files_send::sent_segment;
use anyhow::{Context, Result, bail};
use jkbase_backup::record::encoding_from_name;
use jkbase_backup::{FileRef, FileRole, Sender};
use jkbase_objectstore::{BackupCopyReader, ObjectStore, PartListRow, SentSegment, ViewPart};
use jkbase_seal::{DataKey, ObjectId};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// Parts read from the copy per blocking call, and checked at the provider per batch.
const PAGE: usize = 1000;

/// A staged index copy's parts, paged on the blocking pool.
pub(crate) struct Parts {
    reader: Arc<BackupCopyReader>,
}

impl Parts {
    /// Open the copy at `path`. Close it (drop) before sealing the copy: opening marks the
    /// file in use.
    pub(crate) async fn open(path: &Path) -> Result<Self> {
        let path = path.to_path_buf();
        let reader = tokio::task::spawn_blocking(move || BackupCopyReader::open(&path))
            .await
            .context("copy reader task")??;
        Ok(Self {
            reader: Arc::new(reader),
        })
    }

    /// The parts in segment order, a page at a time.
    pub(crate) fn pages(&self) -> Pages<'_> {
        Pages {
            parts: self,
            after: None,
            done: false,
        }
    }
}

/// A cursor over a copy's parts.
pub(crate) struct Pages<'a> {
    parts: &'a Parts,
    after: Option<String>,
    done: bool,
}

impl Pages<'_> {
    pub(crate) async fn next(&mut self) -> Result<Option<Vec<ViewPart>>> {
        if self.done {
            return Ok(None);
        }
        let (reader, after) = (self.parts.reader.clone(), self.after.clone());
        let page = tokio::task::spawn_blocking(move || reader.parts(after.as_deref(), PAGE))
            .await
            .context("copy reader task")??;
        match page.last() {
            None => {
                self.done = true;
                Ok(None)
            }
            Some(last) => {
                self.after = Some(last.segment.clone());
                Ok(Some(page))
            }
        }
    }
}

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
    /// Every list the record names, as it names them.
    pub(crate) named: Vec<FileRef>,
    /// Lists sent by this copy.
    pub(crate) written: u64,
    /// Nightly lists forgotten as under half live.
    pub(crate) compacted: u64,
    /// Parts the copy names, every one checked at the provider.
    pub(crate) parts: u64,
}

/// Parts waiting for a list, and the lists sent for them.
struct Batch<'a> {
    key: &'a DataKey,
    /// Where lists go: the copy's own bucket.
    sender: &'a Sender,
    /// `Some` for nightly lists, which the engine records.
    record_in: Option<&'a ObjectStore>,
    max: usize,
    entries: Vec<FileRef>,
    members: Vec<(String, String)>,
    lists: Lists,
}

impl Batch<'_> {
    async fn push(&mut self, part: &ViewPart, f: FileRef) -> Result<()> {
        self.members
            .push((part.segment.clone(), part.sent.file_id.clone()));
        self.entries.push(f);
        if self.entries.len() >= self.max {
            self.flush().await?;
        }
        Ok(())
    }

    /// Send the waiting parts as one list; a nightly one is recorded once it is off-host.
    async fn flush(&mut self) -> Result<()> {
        if self.entries.is_empty() {
            return Ok(());
        }
        let entries = std::mem::take(&mut self.entries);
        let members = std::mem::take(&mut self.members);
        let n = entries.len() as u64;
        let list = self
            .sender
            .send_part_list(self.key, entries)
            .await
            .context("sending a part list")?;
        if let Some(store) = self.record_in {
            let row = PartListRow {
                sent: sent_segment(&list),
                entries: n,
            };
            store
                .record_part_list(&row, members)
                .await
                .context("recording a part list")?;
        }
        self.lists.written += 1;
        self.lists.named.push(list);
        Ok(())
    }
}

/// Check a page of parts at the nightly bucket, then queue those in no `kept` list.
async fn list_page(
    batch: &mut Batch<'_>,
    nightly: &Sender,
    page: Vec<ViewPart>,
    kept: &HashSet<String>,
) -> Result<()> {
    let refs = page
        .iter()
        .map(|p| file_ref(batch.key, &p.sent, FileRole::Part))
        .collect::<Result<Vec<_>>>()?;
    let missing = nightly.check_present(&refs).await?.len();
    if missing > 0 {
        bail!("{missing} parts the copy names are not at the provider as sent");
    }
    batch.lists.parts += refs.len() as u64;
    for (p, f) in page.iter().zip(refs) {
        if !p.sent.list.as_ref().is_some_and(|l| kept.contains(l)) {
            batch.push(p, f).await?;
        }
    }
    Ok(())
}

/// The nightly copy's lists: kept lists named again, the rest of its parts in new lists
/// sent to `nightly` and recorded in `store` (module docs). Every part is checked first.
pub(crate) async fn nightly(
    store: &ObjectStore,
    parts: &Parts,
    key: &DataKey,
    nightly: &Sender,
    max_entries: usize,
) -> Result<Lists> {
    let rows: HashMap<String, PartListRow> = store.part_lists().await?.into_iter().collect();
    let mut live: HashMap<String, u64> = HashMap::new();
    let mut pages = parts.pages();
    while let Some(page) = pages.next().await? {
        for l in page.iter().filter_map(|p| p.sent.list.as_ref()) {
            if rows.contains_key(l) {
                *live.entry(l.clone()).or_default() += 1;
            }
        }
    }
    // Half live or better is named again; less (none included) is forgotten, its live parts
    // relisted below. Forgotten first: a crash after leaves them unlisted, never misnamed.
    let (kept, gone): (Vec<_>, Vec<_>) = rows.iter().partition(|(id, row)| {
        let n = live.get(*id).copied().unwrap_or(0);
        n > 0 && n.saturating_mul(2) >= row.entries
    });
    let gone: Vec<String> = gone.into_iter().map(|(id, _)| id.clone()).collect();
    if !gone.is_empty() {
        store.forget_part_lists(&gone).await?;
    }
    let mut batch = Batch {
        key,
        sender: nightly,
        record_in: Some(store),
        max: max_entries,
        entries: Vec::new(),
        members: Vec::new(),
        lists: Lists {
            compacted: gone.iter().filter(|id| live.contains_key(*id)).count() as u64,
            ..Lists::default()
        },
    };
    for (_, row) in &kept {
        batch
            .lists
            .named
            .push(file_ref(key, &row.sent, FileRole::PartList)?);
    }
    let kept: HashSet<String> = kept.into_iter().map(|(id, _)| id.clone()).collect();
    let mut pages = parts.pages();
    while let Some(page) = pages.next().await? {
        list_page(&mut batch, nightly, page, &kept).await?;
    }
    batch.flush().await?;
    Ok(batch.lists)
}

/// The hourly copy's lists: every part, checked in the nightly bucket, listed afresh in the
/// hourly one (module docs). Nothing is recorded.
pub(crate) async fn hourly(
    parts: &Parts,
    key: &DataKey,
    nightly: &Sender,
    hourly: &Sender,
    max_entries: usize,
) -> Result<Lists> {
    let mut batch = Batch {
        key,
        sender: hourly,
        record_in: None,
        max: max_entries,
        entries: Vec::new(),
        members: Vec::new(),
        lists: Lists::default(),
    };
    let none = HashSet::new();
    let mut pages = parts.pages();
    while let Some(page) = pages.next().await? {
        list_page(&mut batch, nightly, page, &none).await?;
    }
    batch.flush().await?;
    Ok(batch.lists)
}
