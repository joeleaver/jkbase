//! How the nightly copies of a project's mail disk stand, for `GET /projects/{id}/backup` and
//! `GET /admin/mail/planes`.
//!
//! **What can't be read is a state of its own**, never an error: one row, perhaps a newer server's, must
//! take neither the rest of its owner's backups nor the operator's list with it.

use super::*;
use crate::store::{CopyVerdict, MailboxPlane};
use jkbase_common::backup::{CopyTimes, LATE_AFTER_SECS};
use jkbase_common::disk_backup::DiskCopyFailure;
use jkbase_common::mail_backup::{CheckedCopy, MailBackup, MailBackupState as State};

/// The mail disk of `project`, `None` if it has none. `on`: this server sends backups away.
pub(super) fn view(state: &AppState, project: &Project, on: bool, now: u64) -> Option<MailBackup> {
    let plane = state.store.mailbox_plane(&project.id);
    let read = plane.and_then(|plane| match plane.filter(MailboxPlane::had_disk) {
        Some(plane) => {
            // By the row or by the mark beside the disk, as the copy job asks. One that can't be read holds.
            let marked =
                || mailbox_disks::marked(git::data_dir(state), &project.id).unwrap_or(true);
            let held = plane.disk_in_between() || marked();
            of_plane(&state.store, project, &plane, (on, held), now).map(Some)
        }
        None => Ok(None),
    });
    read.unwrap_or_else(|e| {
        tracing::warn!(project_id = %project.id, error = %format!("{e:#}"), "mail backup's state can't be read");
        Some(MailBackup {
            state: State::Unreadable,
            ..MailBackup::default()
        })
    })
}

fn of_plane(
    store: &Store,
    project: &Project,
    plane: &MailboxPlane,
    (on, held): (bool, bool),
    now: u64,
) -> anyhow::Result<MailBackup> {
    let since = plane.disk_made_unix.unwrap_or(plane.created_unix);
    let mut out = MailBackup {
        since_unix: Some(since),
        // The job makes the item: where it never runs, nothing else would call this late.
        late: crate::store::is_to_come(since, now) || now.saturating_sub(since) >= LATE_AFTER_SECS,
        ..MailBackup::default()
    };
    if let Some((id, row)) = store.mail_disk_row(project, &plane.mbx_id)? {
        // The next copy depends on it.
        store.unrecorded_upload(&id, now)?;
        let copies = store.fit_mail_copies(&id, now)?;
        out.since_unix = Some(row.created_unix);
        out.late = store.nightly_age(&id, &row, now)?.late;
        out.newer_copy_bad = copies.newest_bad;
        out.last_attempt = row.last_attempt;
        out.last_copy = copies.last.as_ref().map(backup::times);
        let checked = copies.checked.and_then(|c| Some((c.verdict?, c)));
        out.last_checked = checked.map(|(v, c)| checked_mail(&v, backup::times(&c)));
    }
    let failed = out.last_attempt.and_then(|a| a.failed);
    out.state = match (on, failed, out.last_copy) {
        (false, ..) => State::Off,
        _ if held => State::OnHold,
        (_, Some(DiskCopyFailure::TooBig), _) => State::TooBig,
        (_, _, None) => State::NoCopy,
        (_, _, Some(_)) => State::Copied,
    };
    Ok(out)
}

/// Without what a failure says of this host.
pub(super) fn for_owner(mut m: MailBackup) -> MailBackup {
    if let Some(why) = m.last_attempt.as_mut().and_then(|a| a.failed.as_mut())
        && *why != DiskCopyFailure::TooBig
    {
        *why = DiskCopyFailure::Other;
    }
    m
}

/// How far the check of `copy` went, by the verdict's own facts and never by the keeper's words, which may
/// quote the guest. One that didn't read the whole store is on the letters alone. Whoever sent it may not
/// have known of the log's end, so there only a yes tells anything.
fn checked_mail(v: &CopyVerdict, copy: CopyTimes) -> CheckedCopy {
    let read: &[&str] = match v.whole_store {
        true => &["mail", "calendars", "contacts", "files"],
        false => &["mail"],
    };
    let missing = v.newest_may_be_missing;
    CheckedCopy {
        copy,
        read: read.iter().map(|r| r.to_string()).collect(),
        newest_may_be_missing: (missing || v.whole_store).then_some(missing),
    }
}
