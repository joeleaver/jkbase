//! Managed mailboxes: a project's **plane** (docs/managed-mailboxes-design.md §8.1), the one row
//! that says it has mailboxes and names their VM, beside the change log and the record of what was
//! purged. The mailboxes are in [`super::mailboxes`], who gets mail in [`super::mailbox_rcpt`].
//!
//! **Bound to the project's incarnation:** a plane counts only while the project has the tenant
//! *and* the generation it was made for, re-read in every transaction. So a project name taken
//! again, even by the same tenant, inherits no mailbox. Everything else hangs off `mbx_id`, which
//! is random and never used twice.

use super::mail_domains::decode;
use super::txn::ReadTxn;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaneState {
    Off,
    /// Asked for; the VM isn't up yet.
    Starting,
    On,
    Upgrading,
    /// Stopped with the project's mail approval. Nothing is deleted.
    Revoked,
    Failed,
    /// Written by a newer binary: takes no mail (`451`), and nothing is deleted for it.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxPlane {
    /// Names the VM's data, copies and host names. Random, never re-used, safe as a DNS label.
    pub mbx_id: String,
    pub project_id: String,
    pub tenant_id: String,
    /// [`Project::generation`] when it was enabled.
    pub generation: String,
    pub state: PlaneState,
    /// The mail server's layer; none until the VM first starts.
    #[serde(default)]
    pub layer: Option<String>,
    #[serde(default)]
    pub settings_version: u32,
    #[serde(default)]
    pub reserved_mem_mib: u32,
    #[serde(default)]
    pub disk_bytes: u64,
    /// The VM has been down so long that new mail waits at its sender (§5.4).
    #[serde(default)]
    pub shut: bool,
    pub max_mailboxes: usize,
    pub created_unix: u64,
}

/// Outcome of [`Store::enable_mailboxes`].
#[derive(Debug, PartialEq, Eq)]
pub enum PlaneEnable {
    Enabled(MailboxPlane),
    /// It already was; nothing written.
    Already(MailboxPlane),
    ProjectGone,
    NotApproved,
}

/// One change to a project's mailboxes. Never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxChangeEntry {
    pub at_unix: u64,
    /// A tenant's id, `operator` or `system`.
    pub who: String,
    pub what: String,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub detail: String,
}

/// Something purged, for the edge's copies that are still on their way ([`Store::mailbox_purged`]).
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Purged {
    at_unix: u64,
}

/// The keys of everything filed under `mbx_id`: `{mbx_id}|…`.
pub(super) fn under(mbx_id: &str) -> (String, String) {
    // `|` then `}`: the next byte.
    (format!("{mbx_id}|"), format!("{mbx_id}}}"))
}

impl Store {
    pub const DEFAULT_MAX_MAILBOXES: usize = 10;
    /// What an operator can raise it to. Every write and every `RCPT` reads all of them.
    pub const MAX_MAILBOXES_CEILING: usize = 200;
    /// Changes kept per plane, newest last.
    pub const MAILBOX_LOG_KEPT: u64 = 1000;
    /// Longer than the edge keeps any copy (§5.4).
    pub const PURGED_KEPT_SECS: u64 = 60 * 24 * 3600;

    /// The project's plane, only while it is this incarnation's.
    pub(super) fn plane_bound_in(
        txn: &impl ReadTxn,
        project_id: &str,
    ) -> Result<Option<MailboxPlane>> {
        let planes = txn.read_table(MAILBOX_PLANE)?;
        let Some(row) = planes.get(project_id)? else {
            return Ok(None);
        };
        let plane: MailboxPlane = decode(row.value())?;
        let projects = txn.read_table(PROJECTS)?;
        let Some(p) = projects.get(project_id)? else {
            return Ok(None);
        };
        let p: Project = decode(p.value())?;
        let same = p.tenant_id.as_deref() == Some(plane.tenant_id.as_str())
            && p.generation.as_deref() == Some(plane.generation.as_str());
        Ok(same.then_some(plane))
    }

    pub fn mailbox_plane(&self, project_id: &str) -> Result<Option<MailboxPlane>> {
        Self::plane_bound_in(&self.db.begin_read()?, project_id)
    }

    /// Every readable plane that is its project's, for the operator.
    pub fn list_mailbox_planes(&self) -> Result<Vec<MailboxPlane>> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for e in txn.open_table(MAILBOX_PLANE)?.iter()? {
            let (k, _) = e?;
            match Self::plane_bound_in(&txn, k.value()) {
                Ok(p) => out.extend(p),
                Err(e) => super::mail_domains::unreadable_row("mailbox plane", k.value(), &e),
            }
        }
        Ok(out)
    }

    /// The plane named `mbx_id`, only while it is its project's and mail is approved for it: what a
    /// mail program's TLS name leads to. Asked with any label a stranger sends, so one that can't
    /// be an id reads nothing.
    pub fn mailbox_plane_named(&self, mbx_id: &str) -> Result<Option<MailboxPlane>> {
        #[derive(Deserialize)]
        struct Named {
            mbx_id: String,
        }
        if !auth::is_mailbox_id("mbx", mbx_id) {
            return Ok(None);
        }
        let txn = self.db.begin_read()?;
        for e in txn.open_table(MAILBOX_PLANE)?.iter()? {
            let (project, row) = e?;
            // One that can't be read is somebody else's trouble.
            if !decode::<Named>(row.value()).is_ok_and(|n| n.mbx_id == mbx_id) {
                continue;
            }
            let Some(plane) = Self::plane_bound_in(&txn, project.value())? else {
                return Ok(None);
            };
            let approved = Self::mail_approved_in(
                &txn.open_table(MAIL_APPROVALS)?,
                &txn.open_table(PROJECTS)?,
                &plane.project_id,
                &plane.tenant_id,
            )?;
            return Ok(approved.then_some(plane));
        }
        Ok(None)
    }

    /// Give `project_id` mailboxes, or start them again after they were off, revoked or failed.
    /// What an earlier incarnation of the project left is dropped first.
    pub fn enable_mailboxes(
        &self,
        project_id: &str,
        tenant_id: &str,
        now: u64,
    ) -> Result<PlaneEnable> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(PlaneEnable::ProjectGone);
        }
        if !Self::mail_approved_in(
            &txn.open_table(MAIL_APPROVALS)?,
            &txn.open_table(PROJECTS)?,
            project_id,
            tenant_id,
        )? {
            return Ok(PlaneEnable::NotApproved);
        }
        let plane = match Self::plane_bound_in(&txn, project_id)? {
            Some(p)
                if !matches!(
                    p.state,
                    PlaneState::Off | PlaneState::Revoked | PlaneState::Failed
                ) =>
            {
                return Ok(PlaneEnable::Already(p));
            }
            Some(p) => MailboxPlane {
                state: PlaneState::Starting,
                ..p
            },
            None => {
                Self::drop_plane_in(&txn, project_id, now)?;
                let generation = {
                    let projects = txn.open_table(PROJECTS)?;
                    let row = projects.get(project_id)?.context("the project is gone")?;
                    decode::<Project>(row.value())?.generation
                };
                MailboxPlane {
                    mbx_id: auth::generate_mailbox_id("mbx"),
                    project_id: project_id.into(),
                    tenant_id: tenant_id.into(),
                    generation: generation.context("the project has no generation")?,
                    state: PlaneState::Starting,
                    layer: None,
                    settings_version: 0,
                    reserved_mem_mib: 0,
                    disk_bytes: 0,
                    shut: false,
                    max_mailboxes: Self::DEFAULT_MAX_MAILBOXES,
                    created_unix: now,
                }
            }
        };
        Self::put_plane_in(&txn, &plane)?;
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, entry(now, tenant_id, "enable"))?;
        txn.commit()?;
        Ok(PlaneEnable::Enabled(plane))
    }

    /// Operator: how many mailboxes the project may have. `None` if it has no plane. A lower
    /// number than it has now only stops new ones.
    pub fn set_max_mailboxes(
        &self,
        project_id: &str,
        max: usize,
        now: u64,
    ) -> Result<Option<MailboxPlane>> {
        anyhow::ensure!(
            (1..=Self::MAX_MAILBOXES_CEILING).contains(&max),
            "a project can have 1 to {} mailboxes",
            Self::MAX_MAILBOXES_CEILING
        );
        let txn = self.db.begin_write()?;
        let Some(mut plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(None);
        };
        if plane.max_mailboxes != max {
            plane.max_mailboxes = max;
            Self::put_plane_in(&txn, &plane)?;
            let mut e = entry(now, "operator", "limits");
            e.detail = format!("at most {max} mailboxes");
            Self::log_mailbox_change_in(&txn, &plane.mbx_id, e)?;
            txn.commit()?;
        }
        Ok(Some(plane))
    }

    fn put_plane_in(txn: &redb::WriteTransaction, plane: &MailboxPlane) -> Result<()> {
        // Written back, a newer binary's state would be lost.
        let known = plane.state != PlaneState::Unknown;
        anyhow::ensure!(
            known,
            "the mailboxes of {} are a newer version's",
            plane.project_id
        );
        txn.open_table(MAILBOX_PLANE)?.insert(
            plane.project_id.as_str(),
            serde_json::to_vec(plane)?.as_slice(),
        )?;
        Ok(())
    }

    /// Project teardown: the plane, its mailboxes and its log. That it is gone is recorded.
    pub fn delete_mailbox_plane(&self, project_id: &str, now: u64) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let had = Self::drop_plane_in(&txn, project_id, now)?;
        txn.commit()?;
        Ok(had)
    }

    /// Whatever plane the row names, bound or not.
    fn drop_plane_in(txn: &redb::WriteTransaction, project_id: &str, now: u64) -> Result<bool> {
        /// All that a teardown needs, so that a row it can't read otherwise doesn't stop it.
        #[derive(Deserialize)]
        struct Named {
            mbx_id: String,
        }
        let plane: Named = {
            let mut planes = txn.open_table(MAILBOX_PLANE)?;
            let Some(row) = planes.remove(project_id)? else {
                return Ok(false);
            };
            decode(row.value())?
        };
        let (lo, hi) = under(&plane.mbx_id);
        for table in [MAILBOXES, MAILBOX_LOG] {
            txn.open_table(table)?
                .retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
        }
        Self::note_purged_in(txn, &plane.mbx_id, now)?;
        Ok(true)
    }

    /// Record that `key`, a plane's id or `{mbx_id}|{mailbox id}`, is gone for good. Never a
    /// project's name, which its next owner's mail would go by.
    pub(super) fn note_purged_in(txn: &redb::WriteTransaction, key: &str, now: u64) -> Result<()> {
        let mut t = txn.open_table(MAILBOX_PURGED)?;
        t.retain(|_, v| {
            // One that can't be read is kept.
            decode::<Purged>(v).map_or(true, |p| {
                now.saturating_sub(p.at_unix) <= Self::PURGED_KEPT_SECS
            })
        })?;
        let row = serde_json::to_vec(&Purged { at_unix: now })?;
        t.insert(key, row.as_slice())?;
        Ok(())
    }

    /// Was this mailbox, or its whole plane, purged? What lets the edge drop a copy for it; no row
    /// and no such record means something is wrong, and the copy is kept (§5.4).
    pub fn mailbox_purged(&self, mbx_id: &str, mailbox_id: &str) -> Result<bool> {
        let t = self.db.begin_read()?.open_table(MAILBOX_PURGED)?;
        Ok(t.get(mbx_id)?.is_some() || t.get(format!("{mbx_id}|{mailbox_id}").as_str())?.is_some())
    }

    pub(super) fn log_mailbox_change_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        e: MailboxChangeEntry,
    ) -> Result<()> {
        let mut t = txn.open_table(MAILBOX_LOG)?;
        let (lo, hi) = under(mbx_id);
        let seq = match t.range(lo.as_str()..hi.as_str())?.next_back() {
            Some(last) => u64::from_str_radix(&last?.0.value()[lo.len()..], 16)? + 1,
            None => 0,
        };
        t.insert(
            format!("{lo}{seq:016x}").as_str(),
            serde_json::to_vec(&e)?.as_slice(),
        )?;
        let oldest = format!(
            "{lo}{:016x}",
            (seq + 1).saturating_sub(Self::MAILBOX_LOG_KEPT)
        );
        t.retain_in(lo.as_str()..oldest.as_str(), |_, _| false)?;
        Ok(())
    }

    /// The project's last `limit` changes, newest first.
    pub fn mailbox_changes(
        &self,
        project_id: &str,
        limit: usize,
    ) -> Result<Vec<MailboxChangeEntry>> {
        let txn = self.db.begin_read()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(Vec::new());
        };
        let (lo, hi) = under(&plane.mbx_id);
        let t = txn.open_table(MAILBOX_LOG)?;
        let newest = t.range(lo.as_str()..hi.as_str())?.rev().take(limit);
        newest.map(|e| decode(e?.1.value())).collect()
    }
}

pub(super) fn entry(now: u64, who: &str, what: &str) -> MailboxChangeEntry {
    MailboxChangeEntry {
        at_unix: now,
        who: who.into(),
        what: what.into(),
        address: String::new(),
        detail: String::new(),
    }
}
