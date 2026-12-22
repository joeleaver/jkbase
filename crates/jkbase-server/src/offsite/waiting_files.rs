//! Files that have waited too long to go off-host. A nightly index copy finishes without the
//! files still queued, so it isn't late ([`super::late_copies`]) however long they wait: a
//! limit reached, uploads that fail, more changing than a turn sends. This says so, about daily.
//!
//! **Since when** is the engine's to know, and an overwrite doesn't start it anew
//! (`jkbase_objectstore`, `WaitingFile::since_unix`). Files there before backups were on have
//! waited longer than anyone could have sent them, so a project counts from when its first
//! index copy was due at the earliest.
//!
//! **A time still to come** ([`is_to_come`]) hides nothing, nor does none: such a file counts.
//!
//! One line a project, with counts and no name in it: a bucket or key is the tenant's own text.

use super::late_copies::{LATE_AFTER_SECS, REPORT_EVERY_SECS, files_item};
use crate::objectstore_service::ObjectStoreService;
use anyhow::Result;
use jkbase_control::store::{Project, Store, is_to_come};
use jkbase_objectstore::OverdueFiles;
use tracing::error;

/// Queued files looked at per project: past it the figures are only the least there are, and
/// none found is not none: that is said too.
const MAX_READ: usize = 100_000;

/// `at` was [`LATE_AFTER_SECS`] ago or more, or says nothing.
fn overdue(at: Option<u64>, now: u64) -> bool {
    at.is_none_or(|t| is_to_come(t, now) || now.saturating_sub(t) >= LATE_AFTER_SECS)
}

/// `project`'s files overdue at `now` among the first `max_read` queued; `None` if none are, and
/// those were all. Reads its index, so opens it: a project being deleted, or without an object
/// store, has none.
async fn overdue_files(
    control: &Store,
    svc: &ObjectStoreService,
    project: &Project,
    now: u64,
    max_read: usize,
) -> Result<Option<OverdueFiles>> {
    let Some((_, item)) = files_item(control, project)? else {
        return Ok(None); // not due yet
    };
    if !overdue(Some(item.created_unix), now) {
        return Ok(None);
    }
    let Some(_gate) = svc.gates().try_enter(&project.id) else {
        return Ok(None);
    };
    let Some(store) = svc.pass_store(&project.id).await? else {
        return Ok(None);
    };
    let found = store
        .overdue_files(move |t| overdue(t, now), max_read)
        .await;
    svc.close_store(store).await;
    Ok(Some(found?).filter(|f| f.files > 0 || !f.all_read))
}

/// When that was last looked into. In memory only: a restart does once more.
pub(crate) struct WaitingReports {
    last: Option<u64>,
    /// [`MAX_READ`], smaller in tests.
    max_read: usize,
}

impl Default for WaitingReports {
    fn default() -> Self {
        Self {
            last: None,
            max_read: MAX_READ,
        }
    }
}

impl WaitingReports {
    /// Log an error for every project with files overdue at `now`, or too many to tell, unless
    /// that was done in the last [`REPORT_EVERY_SECS`]. Returns them. One that can't be
    /// read hides no other.
    pub(crate) async fn report(
        &mut self,
        control: &Store,
        svc: &ObjectStoreService,
        now: u64,
    ) -> Vec<(String, OverdueFiles)> {
        // A clock set back must not silence it: any distance counts.
        if self
            .last
            .is_some_and(|t| now.abs_diff(t) < REPORT_EVERY_SECS)
        {
            return Vec::new();
        }
        let projects = match control.list_projects() {
            Ok(p) => p,
            Err(e) => {
                error!(error = %format!("{e:#}"), "off-host files: can't tell which wait too long");
                return Vec::new();
            }
        };
        self.last = Some(now);
        let mut reported = Vec::new();
        for project in projects {
            match overdue_files(control, svc, &project, now, self.max_read).await {
                Ok(None) => {}
                Ok(Some(f)) if f.files == 0 => {
                    error!(project = %project.id, checked = self.max_read,
                        "off-host files: the project has too many files waiting to check them all; none of those checked has waited two days, others may have");
                    reported.push((project.id, f));
                }
                Ok(Some(f)) => {
                    error!(project = %project.id, files = f.files, bytes = f.bytes,
                        at_least = !f.all_read,
                        hours = ?f.since_unix.map(|t| now.saturating_sub(t) / 3600),
                        "off-host files: the project has files that have waited two days or more to be backed up");
                    reported.push((project.id, f));
                }
                Err(e) => error!(project = %project.id, error = %format!("{e:#}"),
                    "off-host files: can't tell whether the project's wait too long"),
            }
        }
        reported
    }
}

#[cfg(test)]
#[path = "waiting_files_tests.rs"]
mod tests;
