//! Managed mailboxes: how far the export of a mailbox is (docs/managed-mailboxes-design.md §8.5). The
//! server does the work (`mail_vm/export.rs`); here is who may ask for one, and what became of it.
//!
//! **A row never says more than is so.** `done` is written once the object is there whole; whatever
//! ends the server in between leaves `waiting` or `running`, which the next one looks up when it
//! starts ([`Store::unsettled_mailbox_exports`]) and ends. A mailbox has the row of its last export only,
//! and a late word about the one before finds another id there and changes nothing.
//!
//! The rows are in [`MAIL_GLOBAL`], which every build has and reads by key only. A table of their own
//! would keep an older build from copying the store.

use super::mail_domains::decode;
use super::mailbox_plane::{entry, under};
use super::*;

const EXPORTS: &str = "mailbox_export:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportState {
    /// For the exports before it: the host makes one at a time.
    Waiting,
    Running,
    /// The archive is in the bucket, whole.
    Done,
    /// There is no archive.
    Failed,
    /// Written by a newer binary.
    #[serde(other)]
    Unknown,
}

/// The last export of a mailbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxExport {
    /// Random. Also in the archive's name.
    pub id: String,
    pub project_id: String,
    pub tenant_id: String,
    pub mbx_id: String,
    pub mailbox_id: String,
    pub address: String,
    pub bucket: String,
    pub key: String,
    pub asked_unix: u64,
    pub state: ExportState,
    #[serde(default)]
    pub ended_unix: Option<u64>,
    /// Why it failed: the host's own words, for the customer.
    #[serde(default)]
    pub why: Option<String>,
    #[serde(default)]
    pub letters: u64,
    #[serde(default)]
    pub letter_bytes: u64,
    #[serde(default)]
    pub events: u64,
    #[serde(default)]
    pub contacts: u64,
    #[serde(default)]
    pub archive_bytes: u64,
    /// The archive was whole, with the numbers above, and was about to be made an object.
    #[serde(default)]
    pub completing: bool,
    /// Whether the mailbox was told. `None` until that was tried.
    #[serde(default)]
    pub noticed: Option<bool>,
}

impl MailboxExport {
    pub fn open(&self) -> bool {
        matches!(self.state, ExportState::Waiting | ExportState::Running)
    }

    /// Something is still to be done about it: at least to tell the mailbox.
    fn unsettled(&self) -> bool {
        self.open() || (self.state == ExportState::Done && self.noticed.is_none())
    }
}

/// What is asked for.
#[derive(Debug, Clone, Copy)]
pub struct NewExport<'a> {
    pub project_id: &'a str,
    pub tenant_id: &'a str,
    pub mailbox_id: &'a str,
    pub id: &'a str,
    pub bucket: &'a str,
    pub key: &'a str,
}

/// Why none was begun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportRefusal {
    Mailbox(MailboxRefusal),
    /// Only a mail server that serves is read.
    MailServer(PlaneState),
    /// This mailbox's last one isn't over.
    Open(ExportState),
    /// Of the project, this address's.
    AnotherWaits(String),
}

impl From<MailboxRefusal> for ExportRefusal {
    fn from(r: MailboxRefusal) -> Self {
        Self::Mailbox(r)
    }
}

impl Mailbox {
    /// Whether its letters can be read out now; the id its mail server knows it by.
    pub fn can_be_exported(&self) -> std::result::Result<&str, MailboxRefusal> {
        self.lets_in()?;
        let account = self.vm_account_id.as_deref();
        account.ok_or(MailboxRefusal::NotReady)
    }
}

fn row_key(mbx_id: &str, mailbox_id: &str) -> String {
    format!("{EXPORTS}{mbx_id}|{mailbox_id}")
}

impl Store {
    /// Write an export down as waiting. Nobody but the project's owner begins one, and only for a
    /// mailbox that people can sign in to.
    pub fn begin_mailbox_export(
        &self,
        new: NewExport<'_>,
        now: u64,
    ) -> Result<std::result::Result<MailboxExport, ExportRefusal>> {
        let NewExport {
            project_id,
            tenant_id,
            mailbox_id,
            ..
        } = new;
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(Err(MailboxRefusal::ProjectGone.into()));
        }
        let approved = Self::mail_approved_in(
            &txn.open_table(MAIL_APPROVALS)?,
            &txn.open_table(PROJECTS)?,
            project_id,
            tenant_id,
        )?;
        if !approved {
            return Ok(Err(MailboxRefusal::NotApproved.into()));
        }
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(Err(MailboxRefusal::NotEnabled.into()));
        };
        if plane.state != PlaneState::On {
            return Ok(Err(ExportRefusal::MailServer(plane.state)));
        }
        let mailbox =
            Self::mailbox_by_id_in(&txn.open_table(MAILBOXES)?, &plane.mbx_id, mailbox_id)?;
        let Some(mailbox) = mailbox else {
            return Ok(Err(MailboxRefusal::NotFound.into()));
        };
        if let Err(r) = mailbox.can_be_exported() {
            return Ok(Err(r.into()));
        }
        for other in Self::exports_in(&txn.open_table(MAIL_GLOBAL)?, &plane.mbx_id)? {
            if other.mailbox_id == mailbox_id && other.open() {
                return Ok(Err(ExportRefusal::Open(other.state)));
            }
            if other.state == ExportState::Waiting {
                return Ok(Err(ExportRefusal::AnotherWaits(other.address)));
            }
        }
        let export = MailboxExport {
            id: new.id.into(),
            project_id: project_id.into(),
            tenant_id: tenant_id.into(),
            mbx_id: plane.mbx_id,
            mailbox_id: mailbox_id.into(),
            address: mailbox.address,
            bucket: new.bucket.into(),
            key: new.key.into(),
            asked_unix: now,
            state: ExportState::Waiting,
            ended_unix: None,
            why: None,
            letters: 0,
            letter_bytes: 0,
            events: 0,
            contacts: 0,
            archive_bytes: 0,
            completing: false,
            noticed: None,
        };
        Self::put_export_in(&txn, &export)?;
        let mut e = entry(now, tenant_id, "export");
        e.address = export.address.clone();
        e.detail = format!("to {}/{}", export.bucket, export.key);
        Self::log_mailbox_change_in(&txn, &export.mbx_id, e)?;
        txn.commit()?;
        Ok(Ok(export))
    }

    /// `step` on the row of the export `seen`, as it is after that. `None`: the mailbox has another by
    /// now, or none.
    pub fn step_mailbox_export(
        &self,
        seen: &MailboxExport,
        step: impl FnOnce(&mut MailboxExport),
    ) -> Result<Option<MailboxExport>> {
        let txn = self.db.begin_write()?;
        let key = row_key(&seen.mbx_id, &seen.mailbox_id);
        let row = {
            let t = txn.open_table(MAIL_GLOBAL)?;
            let row = t.get(key.as_str())?;
            row.map(|v| decode::<MailboxExport>(v.value()))
                .transpose()?
        };
        let Some(mut row) = row.filter(|r| r.id == seen.id) else {
            return Ok(None);
        };
        step(&mut row);
        Self::put_export_in(&txn, &row)?;
        txn.commit()?;
        Ok(Some(row))
    }

    /// The mailbox's last one.
    pub fn mailbox_export(&self, mbx_id: &str, mailbox_id: &str) -> Result<Option<MailboxExport>> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_GLOBAL)?;
        let row = t.get(row_key(mbx_id, mailbox_id).as_str())?;
        row.map(|v| decode(v.value())).transpose()
    }

    /// Everybody's that aren't over, or whose mailbox wasn't told. One that can't be read is left alone.
    pub fn unsettled_mailbox_exports(&self) -> Result<Vec<MailboxExport>> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_GLOBAL)?;
        let mut open = Vec::new();
        for row in t.range(EXPORTS..)? {
            let (key, row) = row?;
            if !key.value().starts_with(EXPORTS) {
                break;
            }
            let row = decode::<MailboxExport>(row.value()).ok();
            open.extend(row.filter(MailboxExport::unsettled));
        }
        Ok(open)
    }

    fn exports_in(
        t: &impl ReadableTable<&'static str, &'static [u8]>,
        mbx_id: &str,
    ) -> Result<Vec<MailboxExport>> {
        let (lo, hi) = under(mbx_id);
        let (lo, hi) = (format!("{EXPORTS}{lo}"), format!("{EXPORTS}{hi}"));
        t.range(lo.as_str()..hi.as_str())?
            .map(|row| decode(row?.1.value()))
            .collect()
    }

    fn put_export_in(txn: &redb::WriteTransaction, export: &MailboxExport) -> Result<()> {
        txn.open_table(MAIL_GLOBAL)?.insert(
            row_key(&export.mbx_id, &export.mailbox_id).as_str(),
            serde_json::to_vec(export)?.as_slice(),
        )?;
        Ok(())
    }

    /// With the mailbox, or with all of the plane's.
    pub(super) fn drop_exports_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        mailbox_id: Option<&str>,
    ) -> Result<()> {
        let mut t = txn.open_table(MAIL_GLOBAL)?;
        match mailbox_id {
            Some(id) => drop(t.remove(row_key(mbx_id, id).as_str())?),
            None => {
                let (lo, hi) = under(mbx_id);
                let (lo, hi) = (format!("{EXPORTS}{lo}"), format!("{EXPORTS}{hi}"));
                t.retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
            }
        }
        Ok(())
    }
}
