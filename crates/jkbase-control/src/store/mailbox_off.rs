//! Managed mailboxes: the ways back out for a project that stays (docs/managed-mailboxes-design.md
//! §8.7). Two steps, both its owner's:
//!
//! **Off** deletes nothing: it is what a revoke does to the plane ([`Store::stop_plane_in`]), so the
//! keeper has one way to take a mail VM down, and enabling starts the same plane again.
//!
//! **Deleting the mail** is what the project's own deletion does to it ([`Store::drop_plane_in`]), and
//! only from a plane that is off. The project, its website and its mail domains stay; so do the
//! platform's domain grant, the start-check needs, and what an operator decided for the project.
//!
//! Beside them, a project's deletion asks here first ([`Store::tombstone_project_with`]): in the
//! transaction that deletes it, so no mailbox made meanwhile goes with it unasked.

use super::mail_domains::unreadable_row;
use super::mailbox_plane::{entry, under};
use super::txn::ReadTxn;
use super::*;

/// Outcome of [`Store::disable_mailboxes`].
#[derive(Debug, PartialEq, Eq)]
pub enum PlaneDisable {
    Disabled(MailboxPlane),
    /// Off or revoked before; nothing written.
    Already(MailboxPlane),
    ProjectGone,
    NotEnabled,
    /// In a state of a newer version's, which can't be written back.
    Unknown,
}

/// Outcome of [`Store::delete_mailboxes`].
#[derive(Debug, PartialEq, Eq)]
pub enum PlaneDelete {
    /// The plane that is gone. Its VM and disk are the keeper's to remove.
    Deleted(Box<MailboxPlane>),
    /// It has to be off first.
    NotOff(PlaneState),
    ProjectGone,
    NotEnabled,
}

/// Outcome of [`Store::tombstone_project_with`].
#[derive(Debug)]
pub enum ProjectDelete {
    Deleted(Project),
    NotFound,
    /// Nothing written: it has mail, and nobody said that this may go too. How many mailboxes, those
    /// that can still be brought back included; `None` if that can't be read.
    HasMail(Option<usize>),
}

impl Store {
    /// Switch the project's mailboxes off, in whatever state they are. Needs no approval: it only
    /// takes away.
    pub fn disable_mailboxes(
        &self,
        project_id: &str,
        tenant_id: &str,
        now: u64,
    ) -> Result<PlaneDisable> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(PlaneDisable::ProjectGone);
        }
        let Some(mut plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(PlaneDisable::NotEnabled);
        };
        match plane.state {
            PlaneState::Off | PlaneState::Revoked => return Ok(PlaneDisable::Already(plane)),
            PlaneState::Unknown => return Ok(PlaneDisable::Unknown),
            PlaneState::Starting | PlaneState::On | PlaneState::Upgrading | PlaneState::Failed => {}
        }
        Self::stop_plane_in(
            &txn,
            &mut plane,
            PlaneState::Off,
            entry(now, tenant_id, "disable"),
        )?;
        txn.commit()?;
        Ok(PlaneDisable::Disabled(plane))
    }

    /// Delete the project's mailboxes for good, with their passwords, the letters held for them, and
    /// all that is on the mail disk. Also without the approval, as every taking away.
    pub fn delete_mailboxes(
        &self,
        project_id: &str,
        tenant_id: &str,
        now: u64,
    ) -> Result<PlaneDelete> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(PlaneDelete::ProjectGone);
        }
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(PlaneDelete::NotEnabled);
        };
        if !matches!(plane.state, PlaneState::Off | PlaneState::Revoked) {
            return Ok(PlaneDelete::NotOff(plane.state));
        }
        // An operator's limit is about the project: deleting and enabling must not lift it.
        Self::keep_mailbox_limit_in(&txn, project_id, plane.max_mailboxes)?;
        Self::drop_plane_in(&txn, project_id, now)?;
        txn.commit()?;
        Ok(PlaneDelete::Deleted(Box::new(plane)))
    }

    /// How many mailboxes have mail in this project; `None` if none has. One that is deleted counts
    /// until its purge. What can't be read may be mail.
    fn mail_kept_in(txn: &impl ReadTxn, project_id: &str) -> Result<Option<Option<usize>>> {
        let plane = match Self::plane_bound_in(txn, project_id) {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(None),
            Err(e) => {
                unreadable_row("mailbox plane", project_id, &e);
                return Ok(Some(None));
            }
        };
        let (lo, hi) = under(&plane.mbx_id);
        let mailboxes = txn.read_table(MAILBOXES)?;
        let n = mailboxes.range(lo.as_str()..hi.as_str())?.count();
        Ok((n > 0).then_some(Some(n)))
    }

    /// [`Store::tombstone_project`] for whoever asks from outside: a project with mail only if
    /// `mail_too`.
    pub fn tombstone_project_with(&self, id: &str, mail_too: bool) -> Result<ProjectDelete> {
        let txn = self.db.begin_write()?;
        if !mail_too && let Some(mailboxes) = Self::mail_kept_in(&txn, id)? {
            return Ok(ProjectDelete::HasMail(mailboxes));
        }
        let Some(project) = Self::tombstone_in(&txn, id)? else {
            return Ok(ProjectDelete::NotFound);
        };
        txn.commit()?;
        Ok(ProjectDelete::Deleted(project))
    }
}
