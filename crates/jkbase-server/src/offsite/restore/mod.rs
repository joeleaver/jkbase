//! `jkbase-server restore-files`: put one project's object store back from an off-host copy, by
//! hand, with the server stopped. Procedure: `docs/restore-files.md`.
//!
//! 1. **Pick** ([`pick`]) the copy by its record's name in the catalogue.
//! 2. **Fetch** ([`fetch`]) its index and every part into staging, checking each against hashes
//!    that lead back to the catalogue. All of it, before anything live is touched, and never
//!    more than the disk has [`room`] for.
//! 3. **Look** ([`slow`]) for the slow-tier copies the index names. Missing ones are reported.
//! 4. **Install** ([`install`]) under the marker the provider check honours. The replaced store
//!    is kept, never deleted.
//!
//! The control store stays open throughout: its lock is what proves no server runs, and keeps one
//! from starting meanwhile. A restore that can't be finished is ended by [`abandon`]. All tenants
//! are hostile, and so is whoever may write the backup bucket: ids and names from a copy are
//! checked before they become paths or requests.

mod abandon;
pub(in crate::offsite) mod by_hand;
pub(crate) mod cli;
pub(in crate::offsite) mod fetch;
pub(in crate::offsite) mod install;
pub(in crate::offsite) mod interrupt;
pub(in crate::offsite) mod pick;
pub(in crate::offsite) mod room;
pub(in crate::offsite) mod slow;
#[cfg(test)]
pub(in crate::offsite) mod tests;

use crate::objectstore_service::is_valid_project_id;
use crate::slow_remote::config::SlowTargets;
use anyhow::{Context, Result, ensure};
use fetch::Staging;
use install::Places;
use jkbase_control::store::{BackupCopy, CDN_MARK_FILE, CdnPurge, Store};
use jkbase_objectstore::{BackupCopyReader, NamedObject, ObjectStore};
use jkbase_s3::S3Client;
use jkbase_seal::{HostKey, Identity};
use room::Free;
use slow::SlowReport;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// How far past every sequence number known the restored index starts: swaps the lost index made
/// after its last copy are known to nobody, and no project makes this many.
pub(in crate::offsite) const SEQ_MARGIN: u64 = 1 << 32;

/// The key that opens the copy.
pub(crate) enum Opener {
    Host(HostKey),
    Recovery(Identity),
}

/// Where the copies are.
pub(crate) struct Sources<'a> {
    pub(crate) nightly: &'a S3Client,
    pub(crate) hourly: Option<&'a S3Client>,
    /// The slow tier's targets; `None`: its copies aren't looked for.
    pub(crate) slow: Option<&'a SlowTargets>,
}

pub(crate) struct Request<'a> {
    pub(crate) project: &'a str,
    /// The copy, by its record's name.
    pub(crate) record: &'a str,
    /// Go on without the objects whose parts are lost.
    pub(crate) allow_missing: bool,
    pub(crate) now: u64,
    /// Asked before anything of a restore is written, with the copy it would go back to: an
    /// error calls it off. Not asked again to finish one whose store is already in place.
    pub(crate) confirm: &'a dyn Fn(&BackupCopy) -> Result<()>,
    /// What is free on the disk a path is on: [`Free::at`], but for tests.
    pub(crate) disk: &'a dyn Fn(&Path) -> Result<Free>,
    /// Fail right after this step, as a crash there would.
    #[cfg(test)]
    pub(crate) crash_after: Option<Step>,
}

/// The steps a crash can fall between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Fetched,
    Staged,
    Marked,
    /// The slow-tier copies the restored index names are off the delete queue.
    Kept,
    MovedAside,
    Exchanged,
    /// The replaced store's files are in the ledger.
    Counted,
    /// Only the marker and the stamp are left.
    Settled,
    /// Only the stamp is left.
    Unmarked,
}

impl Request<'_> {
    fn done(&self, _step: Step) -> Result<()> {
        #[cfg(test)]
        ensure!(self.crash_after != Some(_step), "crashed after {_step:?}");
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Restored(Report),
    /// An earlier run had already put the store in place; this one finished its bookkeeping.
    Finished {
        replaced: Option<PathBuf>,
    },
}

#[derive(Debug)]
pub(crate) struct Report {
    pub(crate) objects: u64,
    /// Objects left out because a part is lost (`allow_missing`).
    pub(crate) left_out: Vec<NamedObject>,
    /// Slow-tier objects of a deleted project, left out: only its data key opened them.
    pub(crate) unreadable: Vec<NamedObject>,
    pub(crate) slow: SlowReport,
    /// Where the store that was live is now.
    pub(crate) replaced: Option<PathBuf>,
}

/// The copy lacks parts, and the operator hasn't said to go on without them.
#[derive(Debug)]
pub(crate) struct PartsLost {
    pub(crate) objects: Vec<NamedObject>,
    /// The first reason.
    pub(crate) why: String,
}

impl std::fmt::Display for PartsLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.objects.len();
        write!(
            f,
            "{n} objects can't be restored: parts of them are gone or damaged off-host"
        )
    }
}

impl std::error::Error for PartsLost {}

/// Restore `req.project`'s object store. `control` is the server's own store at `data_dir`, held
/// open for as long as this runs. On an error the live store is as it was, or (the marker still
/// up, after the exchange) wholly the restored one; running the same request again carries on.
pub(crate) async fn restore(
    control: &Store,
    data_dir: &Path,
    from: Sources<'_>,
    opener: &Opener,
    req: Request<'_>,
) -> Result<Outcome> {
    let (pid, record) = (req.project, req.record);
    ensure!(is_valid_project_id(pid), "{pid:?} is not a project id");
    let places = Places::of(data_dir, pid);
    let under_way = places.marker()?;
    if let Some(m) = &under_way {
        ensure!(
            m.project == pid && m.record == record,
            "a restore of project {} from {} is unfinished: run that one again first, \
             or end it with --abandon",
            m.project,
            m.record
        );
    }
    let stuck = "this restore is unfinished and can't go on; --abandon ends it";
    let picked = match pick::pick(control, pid, record) {
        Err(e) if under_way.is_some() => return Err(e.context(stuck)),
        r => r?,
    };
    if let Some(m) = &under_way {
        ensure!(
            m.generation == picked.project.generation,
            "{stuck}: project {pid} was deleted and made again since"
        );
        if places.swapped(m)? {
            let replaced = install::finish(control, &places, &picked.project, m, &req).await?;
            return Ok(Outcome::Finished { replaced });
        }
    }
    if !pick::in_date(&picked.copy, req.now) {
        warn!("that hourly copy is past its 2 days: its files may be gone");
    }
    if let Some(why) = pick::absent(&picked.copy) {
        warn!("by the keeper's reports that copy is {why}; trying it all the same");
    }
    if picked.copy.verdict.is_some_and(|v| !v.good) {
        warn!("the keeper found that copy bad when it checked it");
    }

    (req.confirm)(&picked.copy)?;
    places.make()?;
    let (root, scratch) = places.prepare(record, under_way.as_ref())?;
    let st = Staging { root, scratch };
    let fetched = fetch::fetch(control, &from, opener, &picked, &st, req.disk).await?;
    info!(
        objects = fetched.checked.objects,
        parts = fetched.checked.parts,
        lost = fetched.lost.len(),
        "copy fetched and checked"
    );
    req.done(Step::Fetched)?;

    let store = ObjectStore::open(&st.root)?;
    let lost: HashSet<String> = fetched.lost.keys().cloned().collect();
    let left_out = store.objects_naming(lost).await?;
    if let Some(why) = fetched.lost.values().next() {
        if !req.allow_missing {
            let why = why.clone();
            return Err(PartsLost {
                objects: left_out,
                why,
            }
            .into());
        }
        for o in &left_out {
            store.delete_object(&o.bucket, &o.key).await?;
        }
    }
    let unreadable = if fetched.same_key {
        Vec::new()
    } else {
        store.adopt_as_new_project().await?
    };
    let slow = slow::check(&store, from.slow).await?;
    let seen = pick::highest_seq(control, pid)?.max(live_seq(&places.live).await);
    let past = seen
        .checked_add(SEQ_MARGIN)
        .context("sequence numbers exhausted")?;
    store.bump_seq_past(past).await?;
    let slow_names = slow::live_names(&store).await?;
    drop(store);

    let marker = install::marker_for(control, under_way, &picked.project, record)?;
    install::seal_staged(&st.root, &marker)?;
    req.done(Step::Staged)?;
    install::raise_marker(&places, &marker)?;
    req.done(Step::Marked)?;
    // Before the restored index is live: the drainer doesn't look at the marker, so a server
    // started after a crash would delete bytes that index names.
    slow::keep(control, &slow_names)?;
    req.done(Step::Kept)?;
    install::move_aside(&places, &st.root, &marker)?;
    req.done(Step::MovedAside)?;
    purge_cdn(control, data_dir, &req)?;
    install::exchange_roots(&places, &marker)?;
    req.done(Step::Exchanged)?;
    let replaced = install::finish(control, &places, &picked.project, &marker, &req).await?;
    Ok(Outcome::Restored(Report {
        objects: fetched.checked.objects - (left_out.len() + unreadable.len()) as u64,
        left_out,
        unreadable,
        slow,
        replaced,
    }))
}

/// The CDN may have files the copy lacks, or others under the same names. The purge goes out when
/// the server starts again; before the exchange, as nothing would make up for it after a crash.
fn purge_cdn(control: &Store, data_dir: &Path, req: &Request<'_>) -> Result<()> {
    if control.cdn_zone_of(req.project)?.is_some() {
        control.cdn_use_mark(&data_dir.join(CDN_MARK_FILE), req.now)?;
        control.cdn_add_purge(req.project, CdnPurge::Everything)?;
    }
    Ok(())
}

/// The live index's sequence number, 0 if there is none to read: the store may be lost or
/// broken, which is what restores are for, and [`SEQ_MARGIN`] covers what it alone knew.
pub(in crate::offsite) async fn live_seq(live: &Path) -> u64 {
    if !ObjectStore::index_path(live).exists() {
        return 0;
    }
    let root = live.to_path_buf();
    // Not by opening the store, which would make a new index of an empty file.
    let read = install::contained(async move {
        Ok(BackupCopyReader::open(&ObjectStore::index_path(&root))?.index_seq()?)
    });
    read.await.unwrap_or_else(|e| {
        warn!(
            error = format!("{e:#}"),
            "the live index can't be read; going by the catalogue"
        );
        0
    })
}
