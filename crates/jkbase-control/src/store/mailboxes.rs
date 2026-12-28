//! Managed mailboxes: the mailboxes and aliases of a project's plane and the rules they keep
//! (docs/managed-mailboxes-design.md §5.2, §8.1, §10).
//!
//! **This table is the truth and the VM follows:** a change is written here under a new `revision`,
//! and the mailbox is pending until the reconciler reports that revision applied.
//!
//! **One customer can't see or block another's address.** Rows are keyed under the plane, never by
//! address alone, and an address can only be on a mail domain that is verified and still the
//! project's in the transaction that writes it. A domain has one owner, so its addresses do too.

use super::mail_domains::{binding_valid_in, decode, unreadable_row};
use super::mailbox_log::MAIL_DELETED;
use super::mailbox_plane::{Purged, entry, under};
use super::mailbox_rules::{Book, Refusable};
use super::*;
use jkbase_common::storage::StorageInUse;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MailboxState {
    Active,
    /// Takes mail; nobody can sign in.
    Suspended,
    /// Takes none. Its addresses stay taken until the purge.
    Deleted,
    /// Written by a newer binary: its mail waits (`451`), and it is changed by nothing here.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppPasswordState {
    Active,
    Revoked,
    /// Not in the VM after a restore (§7).
    Lost,
    #[serde(other)]
    Unknown,
}

/// What the host knows of an app password: never the secret, nor the VM's number for it, which is
/// used again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPassword {
    pub tag: String,
    pub name: String,
    pub state: AppPasswordState,
    #[serde(default)]
    pub created_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mailbox {
    /// The host's own id: random, never used twice, so an address taken again isn't the old one.
    pub id: String,
    /// The main address, canonical. Never changes.
    pub address: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub quota_bytes: u64,
    /// What the VM last reported: in use, and held in its own queue.
    #[serde(default)]
    pub used_bytes: u64,
    #[serde(default)]
    pub queued_bytes: u64,
    #[serde(default)]
    pub used_unix: Option<u64>,
    pub state: MailboxState,
    /// Also the number of this deletion, which the VM's account is marked with: higher than that of
    /// any before it, so a second or two late if they come that fast.
    #[serde(default)]
    pub deleted_unix: Option<u64>,
    /// The last deletion it came back from, by its `deleted_unix`.
    #[serde(default)]
    pub undeleted: Option<u64>,
    /// When its restored disk went into service: a deletion from before counts from then, as nobody
    /// can tell whether it was undone ([`super::mailbox_restore`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_from: Option<u64>,
    /// It was suspended when it was deleted, and is again when it comes back.
    #[serde(default)]
    pub was_suspended: bool,
    /// The mailbox's id in the VM: set once the VM has confirmed that it exists.
    #[serde(default)]
    pub vm_account_id: Option<String>,
    /// The VM refuses this one mailbox while others work (§5.4).
    #[serde(default)]
    pub refused: bool,
    #[serde(default)]
    pub passwords: Vec<AppPassword>,
    /// The revision that last took a way in from somebody, until the VM is known to have done so:
    /// as long as it is set, nobody gets to the plane's VM ([`Store::mail_sign_in_shut`]).
    #[serde(default)]
    pub closing: Option<u64>,
    /// The link that gives its owner an app password, until it is used, replaced or withdrawn.
    #[serde(default)]
    pub setup: Option<SetupLink>,
    /// How many links there were, those withdrawn counted too: which one was the last.
    #[serde(default)]
    pub setups: u64,
    /// Counts the changes made here; `applied` is the last one the VM has.
    pub revision: u64,
    #[serde(default)]
    pub applied: u64,
    pub created_unix: u64,
}

impl Mailbox {
    pub fn pending(&self) -> bool {
        self.applied < self.revision
    }

    /// When a deleted mailbox may be purged, and can no longer come back.
    pub fn purge_unix(&self) -> Option<u64> {
        let from = self
            .deleted_unix
            .map(|t| t.max(self.kept_from.unwrap_or(0)));
        from.map(|t| t.saturating_add(Store::MAILBOX_KEPT_SECS))
    }

    /// The number of the deletion that stands, or else of the last one undone; 0 without any.
    pub fn deletion(&self) -> u64 {
        self.deleted_unix.or(self.undeleted).unwrap_or(0)
    }

    /// Nothing the VM is told differs.
    fn same_in_vm(&self, other: &Self) -> bool {
        let told = |m: &Self| Self {
            setup: None,
            setups: 0,
            ..m.clone()
        };
        told(self) == told(other)
    }

    pub(super) fn has(&self, address: &str) -> bool {
        self.address == address || self.aliases.iter().any(|a| a == address)
    }
}

/// What [`Store::change_mailbox`] changes; empty changes nothing.
#[derive(Debug, Clone, Default)]
pub struct MailboxChange {
    pub quota_bytes: Option<u64>,
    pub suspended: Option<bool>,
    /// Taken off first, then `add_aliases` are put on.
    pub remove_aliases: Vec<String>,
    pub add_aliases: Vec<String>,
}

/// What the VM says of one mailbox, for [`Store::note_mailbox_use`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxUse {
    pub mailbox_id: String,
    pub used_bytes: u64,
    /// Held in the VM's own queue.
    pub queued_bytes: u64,
}

/// Outcome of [`Store::purge_mailbox`].
#[derive(Debug, PartialEq, Eq)]
pub enum MailboxPurge {
    Done,
    /// It isn't deleted, or not for long enough.
    NotDue,
    NotFound,
}

/// What the log says of a change: numbers and addresses only.
fn describe(old: Option<&Mailbox>, new: &Mailbox) -> String {
    let mut out = Vec::new();
    if old.map(|o| o.quota_bytes) != Some(new.quota_bytes) {
        out.push(format!("quota {} MiB", new.quota_bytes >> 20));
    }
    if old.is_some_and(|o| o.state != new.state) {
        out.push(format!("{:?}", new.state).to_lowercase());
    }
    let had = old.map_or(&[][..], |o| &o.aliases);
    if old.is_some_and(|o| new.setup.is_some() && o.setups != new.setups) {
        out.push("setup link".into());
    }
    if old.is_some_and(|o| o.setup.is_some()) && new.setup.is_none() {
        out.push("setup link withdrawn".into());
    }
    out.extend(new.passwords.iter().filter_map(|p| {
        let had = old.and_then(|o| o.passwords.iter().find(|h| h.tag == p.tag));
        let state = format!("{:?}", p.state).to_lowercase();
        (had.map(|h| h.state) != Some(p.state))
            .then(|| format!("password {} ({}) {state}", p.tag, p.name))
    }));
    out.extend(
        new.aliases
            .iter()
            .filter(|a| !had.contains(a))
            .map(|a| format!("+{a}")),
    );
    out.extend(
        had.iter()
            .filter(|a| !new.aliases.contains(a))
            .map(|a| format!("-{a}")),
    );
    out.join(", ")
}

impl Store {
    pub const DEFAULT_MAILBOX_QUOTA: u64 = 2 << 30;
    pub const MIN_MAILBOX_QUOTA: u64 = 512 << 20;
    pub const MAX_MAILBOX_QUOTA: u64 = 50 << 30;
    /// Beside the roles, which a mailbox may get without asking.
    pub const MAX_MAILBOX_ALIASES: usize = 20;
    /// Aliases with the roles: two for each domain the mailbox can have an address on.
    pub const MAX_MAILBOX_ADDRESSES: usize =
        Self::MAX_MAILBOX_ALIASES + 2 * (Self::MAX_MAILBOX_ALIASES + 1);
    /// How long a deleted mailbox can come back and its addresses stay taken.
    pub const MAILBOX_KEPT_SECS: u64 = 30 * 24 * 3600;

    /// Every row of a plane. `Err` if one can't be read: the rules can't be kept without it.
    pub(super) fn mailbox_rows(
        t: &impl ReadableTable<&'static str, &'static [u8]>,
        mbx_id: &str,
    ) -> Result<Vec<Mailbox>> {
        let (lo, hi) = under(mbx_id);
        t.range(lo.as_str()..hi.as_str())?
            .map(|e| decode(e?.1.value()))
            .collect()
    }

    /// Every write of a row.
    pub(super) fn put_mailbox(
        t: &mut redb::Table<&'static str, &'static [u8]>,
        mbx_id: &str,
        m: &Mailbox,
    ) -> Result<()> {
        anyhow::ensure!(m.known(), "mailbox {} is a newer version's", m.id);
        let key = format!("{mbx_id}|{}", m.address);
        t.insert(key.as_str(), serde_json::to_vec(m)?.as_slice())?;
        Ok(())
    }

    /// The project's mail domains that are verified and still its own.
    fn ready_mail_domains_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
        tenant_id: &str,
    ) -> Result<HashSet<String>> {
        let mail = txn.open_table(MAIL_DOMAINS)?;
        let (domains, projects) = (txn.open_table(DOMAINS)?, txn.open_table(PROJECTS)?);
        let index = txn.open_table(MAIL_DOMAINS_BY_PROJECT)?;
        let (lo, hi) = (format!("{project_id}:"), format!("{project_id};"));
        let mut out = HashSet::new();
        for e in index.range(lo.as_str()..hi.as_str())? {
            let key = e?.0;
            let domain = &key.value()[lo.len()..];
            let Some(row) = mail.get(domain)? else {
                continue;
            };
            let md: MailDomain = match decode(row.value()) {
                Ok(md) => md,
                Err(e) => {
                    unreadable_row("mail domain", domain, &e);
                    continue;
                }
            };
            if md.status == MailDomainStatus::Verified
                && md.project_id == project_id
                && md.tenant_id == tenant_id
                && binding_valid_in(&domains, &projects, &md)?
            {
                out.insert(md.domain);
            }
        }
        Ok(out)
    }

    /// Run `rule` on the project's mailboxes and write what it changed: each changed row under a
    /// new revision, and one line in the log. Everything is read and decided in one transaction,
    /// but for `storage`, a walk over files: it is as old as the caller's measuring.
    pub(super) fn edit_mailboxes(
        &self,
        project_id: &str,
        by: By,
        what: &str,
        storage: StorageInUse,
        now: u64,
        rule: impl FnOnce(&mut Book) -> Refusable<usize>,
    ) -> Result<Refusable<Mailbox>> {
        let tenant_id = by.tenant_id;
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(Err(MailboxRefusal::ProjectGone));
        }
        // Taking away is the one thing a project without approval can still do.
        if !["delete", "revoke password", "cancel setup link"].contains(&what)
            && !Self::mail_approved_in(
                &txn.open_table(MAIL_APPROVALS)?,
                &txn.open_table(PROJECTS)?,
                project_id,
                tenant_id,
            )?
        {
            return Ok(Err(MailboxRefusal::NotApproved));
        }
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(Err(MailboxRefusal::NotEnabled));
        };
        let storage_max = match txn.open_table(QUOTAS)?.get(project_id)? {
            Some(v) => decode::<QuotaLimits>(v.value())?.storage_bytes_max,
            None => DEFAULT_QUOTA.storage_bytes_max,
        };
        let before = Self::mailbox_rows(&txn.open_table(MAILBOXES)?, &plane.mbx_id)?;
        let mut book = Book {
            by,
            max: plane.max_mailboxes,
            storage_max,
            storage,
            ready: Self::ready_mail_domains_in(&txn, project_id, tenant_id)?,
            rows: before.clone(),
        };
        let i = match rule(&mut book) {
            Ok(i) => i,
            Err(r) => return Ok(Err(r)),
        };
        let changed = |j: &usize| before.get(*j) != Some(&book.rows[*j]);
        let changed: Vec<usize> = (0..book.rows.len()).filter(changed).collect();
        if changed.iter().any(|j| !book.rows[*j].known()) {
            return Ok(Err(MailboxRefusal::Unknown));
        }
        if !changed.is_empty() {
            let mut t = txn.open_table(MAILBOXES)?;
            // Who else it touched: a role has one holder.
            let mut others = String::new();
            for j in changed {
                let m = &mut book.rows[j];
                if m.state != MailboxState::Active {
                    m.withdraw_setup();
                }
                if before.get(j).is_none_or(|old| !m.same_in_vm(old)) {
                    m.revision += 1;
                }
                if before.get(j).is_some_and(|old| m.takes_a_way_in(old)) {
                    m.closing = Some(m.revision);
                }
                Self::put_mailbox(&mut t, &plane.mbx_id, m)?;
                if j != i {
                    others += &format!("; {}: {}", m.address, describe(before.get(j), m));
                }
            }
            drop(t);
            // With the operator's token it may give what the owner alone can't.
            let who = if by.operator { "operator" } else { tenant_id };
            let mut e = entry(now, who, what);
            e.address = book.rows[i].address.clone();
            e.detail = describe(before.get(i), &book.rows[i]) + &others;
            // A password's name need not be ASCII.
            let end = (0..=4096).rev().find(|i| e.detail.is_char_boundary(*i));
            e.detail.truncate(end.unwrap_or(0));
            Self::log_mailbox_change_in(&txn, &plane.mbx_id, e)?;
            txn.commit()?;
        }
        Ok(Ok(book.rows.swap_remove(i)))
    }

    /// Add a mailbox, if the disk it needs fits the project's storage quota beside `storage`. One
    /// that is there with the same quota (or none asked) is returned as it is.
    pub fn add_mailbox(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        quota_bytes: Option<u64>,
        storage: StorageInUse,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        self.edit_mailboxes(project_id, by, "add", storage, now, |b| {
            b.add(address, quota_bytes, now)
        })
    }

    pub fn change_mailbox(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        change: &MailboxChange,
        storage: StorageInUse,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        if change.too_long() {
            return Ok(Err(MailboxRefusal::TooManyAliases));
        }
        self.edit_mailboxes(project_id, by, "change", storage, now, |b| {
            b.change(address, change)
        })
    }

    /// Delete a mailbox: it can come back for [`Self::MAILBOX_KEPT_SECS`].
    pub fn delete_mailbox(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        self.edit_mailboxes(
            project_id,
            by,
            "delete",
            StorageInUse::default(),
            now,
            |b| b.delete(address, now),
        )
    }

    pub fn restore_mailbox(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        self.edit_mailboxes(
            project_id,
            by,
            "restore",
            StorageInUse::default(),
            now,
            |b| b.restore(address, now),
        )
    }

    /// The project's mailboxes by address, deleted ones included. `None` without a plane.
    pub fn list_mailboxes(&self, project_id: &str) -> Result<Option<Vec<Mailbox>>> {
        let txn = self.db.begin_read()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(None);
        };
        Self::mailbox_rows(&txn.open_table(MAILBOXES)?, &plane.mbx_id).map(Some)
    }

    /// The row of `mailbox_id`, by the ids alone: what the VM's side knows.
    pub(super) fn mailbox_by_id_in(
        t: &impl ReadableTable<&'static str, &'static [u8]>,
        mbx_id: &str,
        mailbox_id: &str,
    ) -> Result<Option<Mailbox>> {
        let rows = Self::mailbox_rows(t, mbx_id)?;
        Ok(rows.into_iter().find(|m| m.id == mailbox_id))
    }

    /// The VM has `revision` of this mailbox, as `vm_account_id`. `false` if there is no such
    /// mailbox or revision; an older one than was already applied changes nothing. One the VM had
    /// refused takes mail again, unless a copy is still being tried: that then tells.
    pub fn mailbox_applied(
        &self,
        mbx_id: &str,
        mailbox_id: &str,
        revision: u64,
        vm_account_id: &str,
    ) -> Result<bool> {
        // The VM's word, kept in a row that every `RCPT` reads.
        let sound = (1..=64).contains(&vm_account_id.len())
            && vm_account_id.bytes().all(|b| b.is_ascii_graphic());
        anyhow::ensure!(sound, "not an account id");
        let target = jkbase_common::mail_inbound::MailboxTarget {
            mbx_id: mbx_id.into(),
            mailbox_id: mailbox_id.into(),
        };
        let txn = self.db.begin_write()?;
        let refusing = Self::refused_copy_in(&txn, &target)?;
        {
            let mut t = txn.open_table(MAILBOXES)?;
            let Some(mut m) = Self::mailbox_by_id_in(&t, mbx_id, mailbox_id)? else {
                return Ok(false);
            };
            if revision > m.revision {
                return Ok(false);
            }
            if revision < m.applied {
                return Ok(true);
            }
            m.applied = revision;
            m.vm_account_id = Some(vm_account_id.into());
            m.refused &= refusing;
            Self::put_mailbox(&mut t, mbx_id, &m)?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// What the plane's VM reports as in use. The guest's word, so it is cut to what an honest one
    /// could come near, and is no change of the mailbox: nothing becomes pending by it. One that
    /// isn't this plane's, or is a newer version's, is passed over.
    pub fn note_mailbox_use(&self, mbx_id: &str, uses: &[MailboxUse], now: u64) -> Result<()> {
        const MOST: u64 = 2 * Store::MAX_MAILBOX_QUOTA;
        let txn = self.db.begin_write()?;
        {
            let mut t = txn.open_table(MAILBOXES)?;
            for mut m in Self::mailbox_rows(&t, mbx_id)? {
                let Some(said) = uses.iter().find(|u| u.mailbox_id == m.id) else {
                    continue;
                };
                if !m.known() {
                    continue;
                }
                m.used_bytes = said.used_bytes.min(MOST);
                m.queued_bytes = said.queued_bytes.min(MOST);
                m.used_unix = Some(now);
                Self::put_mailbox(&mut t, mbx_id, &m)?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    /// Forget a deleted mailbox whose time is up, and free its addresses. Call it once the VM has
    /// destroyed the account: until then a new mailbox at the address could find the old mail.
    pub fn purge_mailbox(&self, mbx_id: &str, mailbox_id: &str, now: u64) -> Result<MailboxPurge> {
        let txn = self.db.begin_write()?;
        if Self::plane_by_id_in(&txn, mbx_id)?.is_some_and(|p| p.in_restore()) {
            return Ok(MailboxPurge::NotDue);
        }
        let m = {
            let mut t = txn.open_table(MAILBOXES)?;
            let Some(m) = Self::mailbox_by_id_in(&t, mbx_id, mailbox_id)? else {
                return Ok(MailboxPurge::NotFound);
            };
            if m.state != MailboxState::Deleted || m.purge_unix().is_none_or(|due| now < due) {
                return Ok(MailboxPurge::NotDue);
            }
            t.remove(format!("{mbx_id}|{}", m.address).as_str())?;
            m
        };
        let purged = Purged {
            at_unix: now,
            deletion: m.deleted_unix,
            ..Default::default()
        };
        Self::note_purged_in(&txn, &format!("{mbx_id}|{mailbox_id}"), &purged)?;
        Self::drop_exports_in(&txn, mbx_id, Some(mailbox_id))?;
        let waited = Self::drop_copies_in(&txn, mbx_id, Some(mailbox_id))?;
        if waited > 0 {
            // Letters of their own, so that they stay in the sum of deleted ones.
            let mut e = entry(now, "system", MAIL_DELETED);
            e.address = m.address.clone();
            e.detail = "held when the mailbox was purged".into();
            e.count = waited;
            Self::log_mailbox_change_in(&txn, mbx_id, e)?;
        }
        let mut e = entry(now, "system", "purge");
        e.address = m.address;
        Self::log_mailbox_change_in(&txn, mbx_id, e)?;
        txn.commit()?;
        Ok(MailboxPurge::Done)
    }
}
