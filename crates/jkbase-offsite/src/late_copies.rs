//! Projects that have gone too long without a finished nightly index copy: no copy may fail to
//! happen in silence. A copy that is dropped, refused, backing off, still queueing or waiting
//! for a key says so at most once each time, or not at all; this says what they all come to.
//!
//! **Read from the catalogue alone**, so a restart loses nothing: the newest nightly copy's row
//! says when one was last finished, and for a project that never had one its Files item says
//! since when one is due. [`note_due`] makes that item as soon as the project has an object
//! store, not only when its first copy starts, so one whose turn never comes counts too; until
//! a copy starts it needs no retire note ([`Store::note_backup_item`]). The item goes with the
//! project's incarnation: a deleted project is not late, and one recreated counts from its own
//! start.
//!
//! **Late, or out of time.** A copy dropped for not finishing in time is counted on the item until
//! one is finished ([`Store::note_copy_out_of_time`]), with the project's files: said with the rest.
//! One lost to a restart, or dropped for want of a place to wait in, isn't counted: only late.
//!
//! **An empty object store counts:** its index is copied like any other. A project without one
//! has nothing to copy.
//!
//! **A time still to come** ([`jkbase_control::store::is_to_come`]: the clock was ahead, then set
//! right) hides nothing. A copy so dated is passed over for the last one that isn't, or for the
//! item's own start; if that too is to come, the project is late at once, as nothing says since
//! when.
//!
//! Hourly copies don't count. They sit in a bucket that keeps them two days, and name nightly
//! part lists.

use super::files_copy::FILES_ITEM;
use anyhow::Result;
use jkbase_backup::{ItemId, ItemKind};
use jkbase_control::store::{BackupItem, Project, Store, Which};
use jkbase_storage::objectstore_service::ObjectStoreService;
use std::collections::HashMap;
use tracing::{error, warn};

pub(crate) use jkbase_common::backup::LATE_AFTER_SECS;
use jkbase_common::backup::OutOfTime;
/// A late project is reported again after this long.
pub(super) const REPORT_EVERY_SECS: u64 = 24 * 60 * 60;

/// A live project with no nightly index copy finished for [`LATE_AFTER_SECS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LateCopy {
    pub(crate) project_id: String,
    pub(crate) item: ItemId,
    /// When the last one was finished; `None` if there never was one.
    pub(crate) last_unix: Option<u64>,
    /// Since when it has gone without: `last_unix`, or when its first was due. Later than now
    /// if the clock was set back since: how long is then unknown.
    pub(crate) since_unix: u64,
    /// Copies begun since and dropped, not finished in the time one has; `None` if none was.
    pub(crate) out_of_time: Option<OutOfTime>,
}

impl LateCopy {
    pub(super) fn message(&self) -> String {
        let late = "off-host index copies: the project has had no finished nightly copy for two days or more";
        match self.out_of_time {
            Some(o) => format!(
                "{late}: {} begun didn't finish within the time a copy has; it had {} files",
                o.copies, o.files
            ),
            None => late.into(),
        }
    }
}

/// `project`'s live Files item, if one was made; an error if it can't be read.
pub(super) fn files_item(
    control: &Store,
    project: &Project,
) -> Result<Option<(ItemId, BackupItem)>> {
    let items = control.live_backup_items(project)?;
    let files = items.find(Which::Named(ItemKind::Files, FILES_ITEM));
    Ok(files.readable()?.map(|(id, i)| (id, i.clone())))
}

/// Make the Files item of every live project that has an object store and no item yet: from now
/// on its first copy is due. One project's error leaves the others noted.
pub(crate) async fn note_due(control: &Store, svc: &ObjectStoreService) -> Result<()> {
    for project in control.projects_read()?.read {
        if let Err(e) = note_project(control, svc, &project).await {
            warn!(project = %project.id, error = %format!("{e:#}"),
                "off-host index copies: couldn't note since when the first is due");
        }
    }
    Ok(())
}

async fn note_project(control: &Store, svc: &ObjectStoreService, project: &Project) -> Result<()> {
    let Some(generation) = &project.generation else {
        return Ok(()); // a row from before generations gets one at open
    };
    if files_item(control, project)?.is_none() && svc.root_in_use(&project.id).await? {
        // Refused if the project was deleted or recreated since it was listed.
        control.note_backup_item(&project.id, generation, ItemKind::Files, FILES_ITEM)?;
    }
    Ok(())
}

/// Every project whose nightly copy is late at `now`, longest first: what the off-host job
/// reports ([`LateReports`]), and all an alert or the console needs. One whose rows can't
/// be read is logged and left out, so it hides no other; the alerts say so (`watch`).
pub(crate) fn late_copies(control: &Store, now: u64) -> Result<Vec<LateCopy>> {
    let mut late = Vec::new();
    for project in control.projects_read()?.read {
        match late_copy(control, &project, now) {
            Ok(l) => late.extend(l),
            Err(e) => error!(project = %project.id, error = %format!("{e:#}"),
                "off-host index copies: can't tell whether the project's is late"),
        }
    }
    late.sort_by(|a, b| (a.since_unix, &a.project_id).cmp(&(b.since_unix, &b.project_id)));
    Ok(late)
}

fn late_copy(control: &Store, project: &Project, now: u64) -> Result<Option<LateCopy>> {
    let Some((id, item)) = files_item(control, project)? else {
        return Ok(None);
    };
    let age = control.nightly_age(&id, &item, now)?;
    Ok(age.late.then(|| LateCopy {
        project_id: project.id.clone(),
        item: id,
        last_unix: age.last_unix,
        since_unix: age.since_unix,
        out_of_time: item.out_of_time,
    }))
}

/// When each late item was last reported. In memory only: a restart reports it once more.
#[derive(Default)]
pub(crate) struct LateReports(HashMap<ItemId, u64>);

impl LateReports {
    /// Log an error for each of `late` not reported in the last [`REPORT_EVERY_SECS`]; returns
    /// those. One no longer late is forgotten, so it is reported at once if it is again.
    pub(crate) fn report(&mut self, late: Vec<LateCopy>, now: u64) -> Vec<LateCopy> {
        let before = std::mem::take(&mut self.0);
        let mut reported = Vec::new();
        for l in late {
            // A clock set back must not silence it: any distance counts.
            let last = before.get(&l.item).copied();
            if let Some(at) = last.filter(|at| now.abs_diff(*at) < REPORT_EVERY_SECS) {
                self.0.insert(l.item, at);
                continue;
            }
            self.0.insert(l.item, now);
            error!(project = %l.project_id, item = %l.item, last_finished_unix = ?l.last_unix,
                hours = now.saturating_sub(l.since_unix) / 3600, "{}", l.message());
            reported.push(l);
        }
        reported
    }
}

#[cfg(test)]
#[path = "late_copies_tests.rs"]
mod tests;
