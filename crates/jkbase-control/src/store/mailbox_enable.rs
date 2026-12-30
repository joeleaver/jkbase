//! Managed mailboxes: switching them on for a project, and what stands in the way of it
//! (docs/managed-mailboxes-design.md §8.1). The console asks the second before it offers the first.
//!
//! **A new plane is refused after [`Store::MAX_PLANES_DELETED`] deletions.** Each deleted one leaves a
//! record for [`Store::PURGED_KEPT_SECS`] and, if it had a disk, its copies in the backup. Every start
//! of a mail VM and every deletion reads all those records, so a project that enables and deletes in a
//! loop would slow down everybody's. Deleting is never refused, nor is starting a plane that is there.

use super::mail_domains::decode;
use super::mailbox_plane::{Purged, entry};
use super::txn::ReadTxn;
use super::*;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_common::needs::MAILBOXES as MAILBOXES_NEED;

/// Outcome of [`Store::enable_mailboxes_by`].
#[derive(Debug, PartialEq, Eq)]
pub enum PlaneEnable {
    Enabled(MailboxPlane),
    /// It already was; nothing written.
    Already(MailboxPlane),
    Refused(EnableRefusal),
}

/// Why a project can't have its mailboxes switched on now. Nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableRefusal {
    ProjectGone,
    NotApproved,
    /// The platform has no mailbox yet, and no operator asked: until then only one switches them on.
    First,
    /// They were deleted too often lately.
    TooManyDeleted {
        /// From then on it can have new ones.
        again_unix: u64,
    },
    /// The host has no memory left for another mail VM.
    NoRoom {
        reserved_mib: u64,
        budget_mib: u64,
    },
}

/// Who asks, and what the host has.
#[derive(Clone, Copy)]
struct Asked<'a> {
    project_id: &'a str,
    tenant_id: &'a str,
    operator: bool,
    budget_mib: u64,
    now: u64,
}

impl Store {
    /// How often a project's mailboxes can be deleted within [`Self::PURGED_KEPT_SECS`] and be
    /// switched on anew.
    pub const MAX_PLANES_DELETED: usize = 10;

    /// Give `project_id` mailboxes, or start them again after they were off, revoked or failed.
    /// What an earlier incarnation of the project left is dropped first. The VM's memory is
    /// reserved in the same transaction, out of `budget_mib` for the whole host.
    ///
    /// Until the platform's first mailbox (the need `mailboxes`) only by an operator: what is
    /// switched on takes memory and leaves a row some older builds can't read, for a project that
    /// can't make a mailbox itself yet.
    pub fn enable_mailboxes_by(
        &self,
        project_id: &str,
        tenant_id: &str,
        operator: bool,
        budget_mib: u64,
        now: u64,
    ) -> Result<PlaneEnable> {
        let asked = Asked {
            project_id,
            tenant_id,
            operator,
            budget_mib,
            now,
        };
        let txn = self.db.begin_write()?;
        if let Some(no) = Self::not_allowed_in(&txn, asked)? {
            return Ok(PlaneEnable::Refused(no));
        }
        let plane = Self::plane_bound_in(&txn, project_id)?;
        if let Some(p) = plane.as_ref().filter(|p| is_enabled(p)) {
            return Ok(PlaneEnable::Already(p.clone()));
        }
        if plane.is_none() {
            Self::drop_plane_in(&txn, project_id, now)?;
        }
        if let Some(no) = Self::no_place_in(&txn, asked, plane.as_ref())? {
            return Ok(PlaneEnable::Refused(no));
        }
        let mut plane = match plane {
            Some(p) => p,
            None => Self::new_plane_in(&txn, asked)?,
        };
        // What it still holds is its own.
        plane.reserved_mem_mib = plane.reserved_mem_mib.max(MAIL_VM_SHARE_MIB);
        plane.go(PlaneState::Starting);
        Self::put_plane_in(&txn, &plane)?;
        let who = if operator { "operator" } else { tenant_id };
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, entry(now, who, "enable"))?;
        txn.commit()?;
        Ok(PlaneEnable::Enabled(plane))
    }

    /// What [`Self::enable_mailboxes_by`] would refuse a customer now; `None` if nothing.
    pub fn enable_refusal(
        &self,
        project_id: &str,
        tenant_id: &str,
        budget_mib: u64,
        now: u64,
    ) -> Result<Option<EnableRefusal>> {
        let asked = Asked {
            project_id,
            tenant_id,
            operator: false,
            budget_mib,
            now,
        };
        let txn = self.db.begin_read()?;
        if let Some(no) = Self::not_allowed_in(&txn, asked)? {
            return Ok(Some(no));
        }
        let plane = Self::plane_bound_in(&txn, project_id)?;
        if plane.as_ref().is_some_and(is_enabled) {
            return Ok(None);
        }
        Self::no_place_in(&txn, asked, plane.as_ref())
    }

    /// The gate for mailboxes: the project is the tenant's, and an operator approved mail for it.
    fn not_allowed_in(txn: &impl ReadTxn, asked: Asked) -> Result<Option<EnableRefusal>> {
        let projects = txn.read_table(PROJECTS)?;
        let project = match projects.get(asked.project_id)? {
            Some(row) => Some(decode::<Project>(row.value())?),
            None => None,
        };
        if project.and_then(|p| p.tenant_id).as_deref() != Some(asked.tenant_id) {
            return Ok(Some(EnableRefusal::ProjectGone));
        }
        let approvals = txn.read_table(MAIL_APPROVALS)?;
        let approved =
            Self::mail_approved_in(&approvals, &projects, asked.project_id, asked.tenant_id)?;
        Ok((!approved).then_some(EnableRefusal::NotApproved))
    }

    /// `plane`: the project's own, if it has one.
    fn no_place_in(
        txn: &impl ReadTxn,
        asked: Asked,
        plane: Option<&MailboxPlane>,
    ) -> Result<Option<EnableRefusal>> {
        if !asked.operator && !Self::needs_in(txn, &MAILBOXES_NEED)? {
            return Ok(Some(EnableRefusal::First));
        }
        if plane.is_none()
            && let Some(again_unix) = Self::deleted_too_often_in(txn, asked)?
        {
            return Ok(Some(EnableRefusal::TooManyDeleted { again_unix }));
        }
        let has = plane.map_or(0, |p| p.reserved_mem_mib);
        let more = MAIL_VM_SHARE_MIB.saturating_sub(has);
        let reserved_mib = Self::mail_vm_memory_in(txn)?.reserved_mib;
        let full = more > 0 && reserved_mib.saturating_add(more.into()) > asked.budget_mib;
        Ok(full.then_some(EnableRefusal::NoRoom {
            reserved_mib,
            budget_mib: asked.budget_mib,
        }))
    }

    /// When the project may have a new plane again, if it can't now. Its name may have been
    /// another's: what was deleted before it was created is not its own doing.
    fn deleted_too_often_in(txn: &impl ReadTxn, asked: Asked) -> Result<Option<u64>> {
        let created = {
            let projects = txn.read_table(PROJECTS)?;
            let row = projects.get(asked.project_id)?;
            let row = row.context("the project is gone")?;
            decode::<Project>(row.value())?.created_at
        };
        let mut deleted = Vec::new();
        for e in txn.read_table(MAILBOX_PURGED)?.iter()? {
            let (key, row) = e?;
            // A mailbox's has a `|`. One that can't be read may be anybody's.
            if key.value().contains('|') {
                continue;
            }
            let Ok(p) = decode::<Purged>(row.value()) else {
                continue;
            };
            if p.project_id.as_deref() == Some(asked.project_id)
                && p.at_unix >= created
                && asked.now.saturating_sub(p.at_unix) <= Self::PURGED_KEPT_SECS
            {
                deleted.push(p.at_unix);
            }
        }
        // The newest first: once the last of these is forgotten, one fewer than the limit is left.
        deleted.sort_unstable_by(|a, b| b.cmp(a));
        let last = deleted.get(Self::MAX_PLANES_DELETED - 1);
        Ok(last.map(|at| at + Self::PURGED_KEPT_SECS + 1))
    }

    fn new_plane_in(txn: &redb::WriteTransaction, asked: Asked) -> Result<MailboxPlane> {
        let generation = {
            let projects = txn.open_table(PROJECTS)?;
            let row = projects.get(asked.project_id)?;
            let row = row.context("the project is gone")?;
            decode::<Project>(row.value())?.generation
        };
        Ok(MailboxPlane {
            mbx_id: auth::generate_mailbox_id("mbx"),
            project_id: asked.project_id.into(),
            tenant_id: asked.tenant_id.into(),
            generation: generation.context("the project has no generation")?,
            state: PlaneState::Off,
            state_seq: 0,
            failure: None,
            vm_recorded: false,
            disk_made: false,
            disk_made_unix: None,
            layer: None,
            settings_version: 0,
            reserved_mem_mib: 0,
            shut: false,
            silent: None,
            upgrade: None,
            restore: None,
            max_mailboxes: Self::kept_mailbox_limit_in(txn, asked.project_id)?
                .unwrap_or(Self::DEFAULT_MAX_MAILBOXES),
            created_unix: asked.now,
        })
    }
}

/// Whether there is nothing to switch on.
fn is_enabled(p: &MailboxPlane) -> bool {
    match p.state {
        PlaneState::Unknown => true,
        // Without memory, from before that was reserved: as if it were new.
        PlaneState::Starting | PlaneState::On | PlaneState::Upgrading => p.reserved_mem_mib > 0,
        PlaneState::Off | PlaneState::Revoked | PlaneState::Failed => false,
    }
}
