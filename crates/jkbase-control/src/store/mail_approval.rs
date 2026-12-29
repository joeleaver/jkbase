//! Managed mail: the per-project **mail approval** (MB2, Joe 2026-12-21; design §4(f)). The first
//! of two levels: a jkbase admin approves which projects get mail at all, then the project's own
//! admins set it up. Without it a project can't add a mail domain, nothing of its is published in
//! our zone, its `[mail.inbound]` takes no mail, and outbound approval (D11, [`super::mail_outbound`])
//! can neither be granted nor take effect. Phase 2 mailboxes hang off the same approval.
//!
//! Approval is `tenant_id`-bound like every mail row: it counts only while the project is still
//! that tenant's, so a slug re-registered by another tenant needs approving again (teardown drops
//! the row too, so normally the same tenant's does as well). Nothing
//! caches it: every gate re-reads it in the transaction it decides in.
//!
//! **Revoking is a stop, not a teardown** (§4(f)): the row stays, `Revoked`, and nothing the
//! project set up is deleted (mail domains, DKIM keys, outbound state, suppressions, mailboxes).
//! Everything that reads approval just stops treating it as approved, so approving again restores
//! it all without the tenant re-verifying DNS. Only managed mailboxes are also marked `revoked`:
//! their VM's memory goes to others, so the project enables them again.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailApprovalState {
    /// The tenant asked (`jkbase mail approval request`); nothing is allowed yet.
    Requested,
    /// An admin approved it.
    Approved,
    /// An admin revoked it. Kept (not deleted) so the admin queue shows it, a tenant's re-request
    /// can't hide it, and the one-time migration never re-grants it.
    Revoked,
    /// Written by a newer binary: treated as not approved.
    #[serde(other)]
    Unknown,
}

/// A project's mail approval row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MailApproval {
    pub project_id: String,
    pub tenant_id: String,
    pub state: MailApprovalState,
    /// The tenant's "what we'd use mail for".
    #[serde(default)]
    pub request_note: String,
    #[serde(default)]
    pub requested_unix: Option<u64>,
    #[serde(default)]
    pub approved_unix: Option<u64>,
    #[serde(default)]
    pub revoked_unix: Option<u64>,
    /// The admin's note on the last approve or revoke.
    #[serde(default)]
    pub admin_note: String,
    /// How many mailboxes the project could have when it deleted them, for those it makes next. An
    /// older server that writes the row drops it: then it is the default again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_mailboxes: Option<usize>,
}

impl MailApproval {
    pub fn approved(&self) -> bool {
        self.state == MailApprovalState::Approved
    }
}

/// Outcome of the approval writes.
#[derive(Debug, PartialEq, Eq)]
pub enum ApprovalWrite {
    Done,
    /// No such project (or, for a tenant's request, not the caller's).
    ProjectGone,
    /// Revoke: there's no approval to revoke.
    NotApproved,
    Unchanged,
}

/// Longest note kept, the tenant's or the admin's.
pub const MAX_APPROVAL_NOTE: usize = 500;
/// `MAIL_GLOBAL` marker: the one-time migration that grants mail approval to every project
/// already approved for outbound has run (so a later revoke is never undone by it).
const BACKFILL_MARKER: &str = "approval_backfill_v1";

fn clip_note(note: &str) -> String {
    note.chars()
        .filter(|c| !c.is_control())
        .take(MAX_APPROVAL_NOTE)
        .collect()
}

impl Store {
    /// The approval row, only while its project is still its tenant's (re-derived on every read).
    pub(super) fn approval_bound_in(
        approvals: &impl ReadableTable<&'static str, &'static [u8]>,
        projects: &impl ReadableTable<&'static str, &'static [u8]>,
        project_id: &str,
    ) -> Result<Option<MailApproval>> {
        let Some(row) = approvals.get(project_id)? else {
            return Ok(None);
        };
        let a: MailApproval = serde_json::from_slice(row.value())?;
        let Some(p) = projects.get(project_id)? else {
            return Ok(None);
        };
        let p: Project = serde_json::from_slice(p.value())?;
        Ok((p.tenant_id.as_deref() == Some(a.tenant_id.as_str())).then_some(a))
    }

    /// Whether `project_id` is mail-approved for `tenant_id` now, over already-open tables: every
    /// gate calls this inside the transaction it decides in.
    pub(super) fn mail_approved_in(
        approvals: &impl ReadableTable<&'static str, &'static [u8]>,
        projects: &impl ReadableTable<&'static str, &'static [u8]>,
        project_id: &str,
        tenant_id: &str,
    ) -> Result<bool> {
        Ok(Self::approval_bound_in(approvals, projects, project_id)?
            .is_some_and(|a| a.approved() && a.tenant_id == tenant_id))
    }

    pub fn get_mail_approval(&self, project_id: &str) -> Result<Option<MailApproval>> {
        let txn = self.db.begin_read()?;
        Self::approval_bound_in(
            &txn.open_table(MAIL_APPROVALS)?,
            &txn.open_table(PROJECTS)?,
            project_id,
        )
    }

    /// Whether `project_id` is mail-approved for its current owner.
    pub fn mail_approved(&self, project_id: &str) -> Result<bool> {
        Ok(self
            .get_mail_approval(project_id)?
            .is_some_and(|a| a.approved()))
    }

    /// The project's current owner, read in `txn`.
    fn project_tenant_in(
        projects: &impl ReadableTable<&'static str, &'static [u8]>,
        project_id: &str,
    ) -> Result<Option<String>> {
        Ok(match projects.get(project_id)? {
            Some(v) => serde_json::from_slice::<Project>(v.value())?.tenant_id,
            None => None,
        })
    }

    /// Record a tenant's request. Idempotent: only the note changes on a row that exists, so a
    /// request never moves an approved or revoked project anywhere. A stale row from a former
    /// owner of the slug is replaced.
    pub fn request_mail_approval(
        &self,
        project_id: &str,
        tenant_id: &str,
        note: &str,
        now: u64,
    ) -> Result<ApprovalWrite> {
        let note = clip_note(note);
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(ApprovalWrite::ProjectGone);
        }
        let current = Self::approval_bound_in(
            &txn.open_table(MAIL_APPROVALS)?,
            &txn.open_table(PROJECTS)?,
            project_id,
        )?;
        let row = match current {
            Some(mut a) => {
                a.request_note = note;
                a.requested_unix.get_or_insert(now);
                a
            }
            None => MailApproval {
                project_id: project_id.to_string(),
                tenant_id: tenant_id.to_string(),
                state: MailApprovalState::Requested,
                request_note: note,
                requested_unix: Some(now),
                approved_unix: None,
                revoked_unix: None,
                admin_note: String::new(),
                max_mailboxes: None,
            },
        };
        txn.open_table(MAIL_APPROVALS)?
            .insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
        txn.commit()?;
        Ok(ApprovalWrite::Done)
    }

    /// Admin: approve `project_id` for mail, for its current owner. Needs no request first (an
    /// admin may approve ahead of one), and approves a revoked project again.
    pub fn approve_mail(&self, project_id: &str, note: &str, now: u64) -> Result<ApprovalWrite> {
        let note = clip_note(note);
        let txn = self.db.begin_write()?;
        let (tenant, current) = {
            let projects = txn.open_table(PROJECTS)?;
            (
                Self::project_tenant_in(&projects, project_id)?,
                Self::approval_bound_in(&txn.open_table(MAIL_APPROVALS)?, &projects, project_id)?,
            )
        };
        let Some(tenant_id) = tenant else {
            return Ok(ApprovalWrite::ProjectGone);
        };
        let row = match current {
            Some(a) if a.approved() => return Ok(ApprovalWrite::Unchanged),
            Some(mut a) => {
                a.state = MailApprovalState::Approved;
                a.approved_unix = Some(now);
                a.admin_note = note;
                a
            }
            None => MailApproval {
                project_id: project_id.to_string(),
                tenant_id,
                state: MailApprovalState::Approved,
                request_note: String::new(),
                requested_unix: None,
                approved_unix: Some(now),
                revoked_unix: None,
                admin_note: note,
                max_mailboxes: None,
            },
        };
        txn.open_table(MAIL_APPROVALS)?
            .insert(project_id, serde_json::to_vec(&row)?.as_slice())?;
        txn.commit()?;
        Ok(ApprovalWrite::Done)
    }

    /// Admin: revoke `project_id`'s mail approval. Only states change; see the module doc.
    pub fn revoke_mail(&self, project_id: &str, note: &str, now: u64) -> Result<ApprovalWrite> {
        let note = clip_note(note);
        let txn = self.db.begin_write()?;
        let (tenant, current) = {
            let projects = txn.open_table(PROJECTS)?;
            (
                Self::project_tenant_in(&projects, project_id)?,
                Self::approval_bound_in(&txn.open_table(MAIL_APPROVALS)?, &projects, project_id)?,
            )
        };
        if tenant.is_none() {
            return Ok(ApprovalWrite::ProjectGone);
        }
        let mut a = match current {
            Some(a) if a.approved() => a,
            Some(a) if a.state == MailApprovalState::Revoked => {
                return Ok(ApprovalWrite::Unchanged);
            }
            _ => return Ok(ApprovalWrite::NotApproved),
        };
        a.state = MailApprovalState::Revoked;
        a.revoked_unix = Some(now);
        a.admin_note = note;
        txn.open_table(MAIL_APPROVALS)?
            .insert(project_id, serde_json::to_vec(&a)?.as_slice())?;
        Self::revoke_plane_in(&txn, project_id, now)?;
        txn.commit()?;
        Ok(ApprovalWrite::Done)
    }

    /// Without a row there is no approval either, and nothing to keep it for.
    pub(super) fn keep_mailbox_limit_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        max: usize,
    ) -> Result<()> {
        let mut approvals = txn.open_table(MAIL_APPROVALS)?;
        let bound = Self::approval_bound_in(&approvals, &txn.open_table(PROJECTS)?, project_id)?;
        if let Some(mut a) = bound {
            a.max_mailboxes = Some(max);
            approvals.insert(project_id, serde_json::to_vec(&a)?.as_slice())?;
        }
        Ok(())
    }

    pub(super) fn kept_mailbox_limit_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
    ) -> Result<Option<usize>> {
        let approvals = txn.open_table(MAIL_APPROVALS)?;
        let bound = Self::approval_bound_in(&approvals, &txn.open_table(PROJECTS)?, project_id)?;
        Ok(bound.and_then(|a| a.max_mailboxes))
    }

    /// Every still-bound approval row, any state (the admin's queue and overview).
    pub fn list_mail_approvals(&self) -> Result<Vec<MailApproval>> {
        let txn = self.db.begin_read()?;
        let approvals = txn.open_table(MAIL_APPROVALS)?;
        let projects = txn.open_table(PROJECTS)?;
        let mut out = Vec::new();
        for entry in approvals.iter()? {
            let (k, _) = entry?;
            if let Some(a) = Self::approval_bound_in(&approvals, &projects, k.value())? {
                out.push(a);
            }
        }
        Ok(out)
    }

    /// Project teardown: drop the approval row.
    pub fn delete_mail_approval(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let removed = txn
            .open_table(MAIL_APPROVALS)?
            .remove(project_id)?
            .is_some();
        txn.commit()?;
        Ok(removed)
    }

    /// The one-time migration (run at [`Store::open`]): mail approval was introduced after outbound
    /// approval, and approved outbound implies it. Every still-bound outbound row that is
    /// `Approved` gets an `Approved` mail approval for the same tenant, unless the project already
    /// has a bound approval row. Runs once (a marker in `MAIL_GLOBAL`), so a revoke after it is
    /// never undone. Returns how many it granted.
    pub(super) fn backfill_mail_approvals_in(txn: &redb::WriteTransaction) -> Result<usize> {
        if txn.open_table(MAIL_GLOBAL)?.get(BACKFILL_MARKER)?.is_some() {
            return Ok(0);
        }
        let grants: Vec<MailApproval> = {
            let outbound = txn.open_table(MAIL_OUTBOUND)?;
            let approvals = txn.open_table(MAIL_APPROVALS)?;
            let projects = txn.open_table(PROJECTS)?;
            let mut grants = Vec::new();
            for entry in outbound.iter()? {
                let (k, v) = entry?;
                // Fail closed on a row this binary can't read: it grants nothing.
                let Ok(o) = serde_json::from_slice::<MailOutbound>(v.value()) else {
                    tracing::error!(
                        project = k.value(),
                        "mail approval backfill: unreadable outbound row"
                    );
                    continue;
                };
                if o.state != OutboundState::Approved
                    || Self::project_tenant_in(&projects, &o.project_id)?.as_deref()
                        != Some(o.tenant_id.as_str())
                    || Self::approval_bound_in(&approvals, &projects, &o.project_id)?.is_some()
                {
                    continue;
                }
                grants.push(MailApproval {
                    project_id: o.project_id.clone(),
                    tenant_id: o.tenant_id.clone(),
                    state: MailApprovalState::Approved,
                    request_note: o.request_note.clone(),
                    requested_unix: Some(o.requested_unix),
                    approved_unix: o.approved_unix,
                    revoked_unix: None,
                    max_mailboxes: None,
                    admin_note: "migrated: approved for outbound before mail approval existed"
                        .into(),
                });
            }
            grants
        };
        {
            let mut approvals = txn.open_table(MAIL_APPROVALS)?;
            for a in &grants {
                approvals.insert(a.project_id.as_str(), serde_json::to_vec(a)?.as_slice())?;
            }
        }
        txn.open_table(MAIL_GLOBAL)?
            .insert(BACKFILL_MARKER, b"1".as_slice())?;
        Ok(grants.len())
    }
}
