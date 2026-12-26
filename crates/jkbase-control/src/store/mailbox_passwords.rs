//! App passwords and setup links of managed mailboxes (docs/managed-mailboxes-design.md §4.4).
//!
//! **No password is here, nor a hash of one:** the VM makes it and keeps the hash. A row has each
//! one's tag, name and state. Only a setup link's secret has its hash here.
//!
//! **Whoever loses a way in, loses it at once,** whether the VM hears of it or not: the change
//! that takes it away sets [`Mailbox::closing`] with it, and while that stands the client ports
//! lead nobody to the VM. It goes once the VM is known to have done it ([`Store::mailbox_shut`]).

use super::mailbox_rules::{Book, Refusable};
use super::*;
use jkbase_common::storage::StorageInUse;
use sha2::{Digest, Sha256};

/// A link that gives the mailbox's owner one app password, once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupLink {
    /// SHA-256 of its secret, in hex. The secret is 256 random bits, so nothing slower is needed.
    pub secret_sha256: String,
    pub created_unix: u64,
    pub expires_unix: u64,
    /// The mailbox's [`Mailbox::setups`] when it was made.
    pub number: u64,
}

/// A setup link that was right, and is spent now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpentLink {
    pub project_id: String,
    pub tenant_id: String,
    pub link: SetupLink,
}

/// A new app password, for [`Store::add_app_password`].
#[derive(Debug, Clone, Copy)]
pub struct NewAppPassword<'a> {
    pub mailbox_id: &'a str,
    pub tag: &'a str,
    pub name: &'a str,
}

fn hashed(secret: &str) -> String {
    let hash = Sha256::digest(secret.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

impl Mailbox {
    /// Its app passwords that work.
    pub fn active_passwords(&self) -> impl Iterator<Item = &AppPassword> {
        let active = |p: &&AppPassword| p.state == AppPasswordState::Active;
        self.passwords.iter().filter(active)
    }

    /// Whoever could sign in to `old` can't, or not with every password.
    pub(super) fn takes_a_way_in(&self, old: &Self) -> bool {
        let stays = |p: &AppPassword| self.active_passwords().any(|q| q.tag == p.tag);
        (old.state == MailboxState::Active && self.state != MailboxState::Active)
            || !old.active_passwords().all(stays)
    }

    /// A link that was sent doesn't work any more, nor can a spent one come back.
    pub(super) fn withdraw_setup(&mut self) {
        self.setup = None;
        self.setups += 1;
    }

    /// The setup link that somebody could still use.
    pub fn open_setup(&self, now: u64) -> Option<&SetupLink> {
        self.setup.as_ref().filter(|l| now < l.expires_unix)
    }

    /// Whether anybody can be let into it now.
    pub(super) fn lets_in(&self) -> Refusable<()> {
        match self.state {
            MailboxState::Active if self.known() => Ok(()),
            MailboxState::Suspended => Err(MailboxRefusal::Suspended),
            MailboxState::Deleted => Err(MailboxRefusal::Deleted),
            MailboxState::Active | MailboxState::Unknown => Err(MailboxRefusal::Unknown),
        }
    }

    /// Whether it can be given an app password now.
    pub fn can_have_password(&self) -> Refusable<()> {
        self.lets_in()?;
        if self.active_passwords().count() >= Store::MAX_APP_PASSWORDS {
            return Err(MailboxRefusal::TooManyPasswords);
        }
        Ok(())
    }
}

/// `name` as it is kept: what a person calls a device, on one line and without what can't be seen.
pub fn app_password_name(name: &str) -> Refusable<String> {
    let name = name.trim();
    let plain = |c: char| c.is_alphanumeric() || c.is_ascii_graphic() || " ’".contains(c);
    let fits = (1..=64).contains(&name.chars().count()) && name.chars().all(plain);
    let kept = fits.then(|| name.to_string());
    kept.ok_or(MailboxRefusal::BadPasswordName)
}

impl Book<'_> {
    fn add_password(&mut self, new: NewAppPassword<'_>, now: u64) -> Refusable<usize> {
        let i = self.rows.iter().position(|m| m.id == new.mailbox_id);
        let i = i.ok_or(MailboxRefusal::NotFound)?;
        let name = app_password_name(new.name)?;
        let m = &mut self.rows[i];
        m.can_have_password()?;
        // Those that ended are kept for the list alone: the last few of them.
        let ended = m.passwords.len() - m.active_passwords().count();
        let mut surplus = ended.saturating_sub(Store::MAX_APP_PASSWORDS);
        m.passwords.retain(|p| {
            let goes = surplus > 0 && p.state != AppPasswordState::Active;
            surplus -= usize::from(goes);
            !goes
        });
        m.passwords.push(AppPassword {
            tag: new.tag.into(),
            name,
            state: AppPasswordState::Active,
            created_unix: now,
        });
        Ok(i)
    }

    fn revoke_password(&mut self, address: &str, tag: &str) -> Refusable<usize> {
        // Of a deleted one too: it can come back, and its passwords with it.
        let i = self.find(address)?;
        let own = self.rows[i].passwords.iter_mut().find(|p| p.tag == tag);
        own.ok_or(MailboxRefusal::NoSuchPassword)?.state = AppPasswordState::Revoked;
        Ok(i)
    }

    fn offer_setup(&mut self, address: &str, secret: &str, now: u64) -> Refusable<usize> {
        let i = self.find_live(address)?;
        let m = &mut self.rows[i];
        m.can_have_password()?;
        m.withdraw_setup();
        m.setup = Some(SetupLink {
            secret_sha256: hashed(secret),
            created_unix: now,
            expires_unix: now.saturating_add(Store::SETUP_LINK_SECS),
            number: m.setups,
        });
        Ok(i)
    }
}

impl Store {
    /// Active ones of a mailbox. The VM itself has no lower limit (process test).
    pub const MAX_APP_PASSWORDS: usize = 20;
    pub const SETUP_LINK_SECS: u64 = 7 * 24 * 3600;

    /// Write down an app password the VM has made, before anyone is told it.
    pub fn add_app_password(
        &self,
        project_id: &str,
        by: By,
        new: NewAppPassword,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        let none = StorageInUse::default();
        self.edit_mailboxes(project_id, by, "add password", none, now, |b| {
            b.add_password(new, now)
        })
    }

    /// From here on nobody gets in with it. Repeating it changes nothing.
    pub fn revoke_app_password(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        tag: &str,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        let none = StorageInUse::default();
        self.edit_mailboxes(project_id, by, "revoke password", none, now, |b| {
            b.revoke_password(address, tag)
        })
    }

    /// Whether the client ports must lead nobody to the VM of `mbx_id`: somebody lost a way in, and
    /// the VM may not know yet. `Err` counts as yes.
    pub fn mail_sign_in_shut(&self, mbx_id: &str) -> Result<bool> {
        let txn = self.db.begin_read()?;
        let rows = Self::mailbox_rows(&txn.open_table(MAILBOXES)?, mbx_id)?;
        Ok(rows.iter().any(|m| m.closing.is_some()))
    }

    /// The VM has taken away every way in that `revision` of this mailbox did.
    pub fn mailbox_shut(&self, mbx_id: &str, mailbox_id: &str, revision: u64) -> Result<()> {
        self.edit_mailbox(mbx_id, mailbox_id, |m| {
            let done = m.closing.is_some_and(|at| at <= revision);
            done.then(|| m.closing = None)
        })?;
        Ok(())
    }

    /// The project's mail VM is about to boot from its disk, which may have lost the last of what the
    /// VM confirmed: the guest's page cache died with it. Whatever was ever taken away counts as not
    /// yet done, until a run over this boot says so. The revision goes up with it, so that a run
    /// that began before doesn't open the ports.
    pub fn mail_vm_starts_cold(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(());
        };
        let mut any = false;
        {
            let mut t = txn.open_table(MAILBOXES)?;
            for mut m in Self::mailbox_rows(&t, &plane.mbx_id)? {
                let ended = |p: &AppPassword| p.state != AppPasswordState::Active;
                let took = m.state != MailboxState::Active || m.passwords.iter().any(ended);
                // A newer version's rows are left as they are, in the VM too.
                if !took || !m.known() {
                    continue;
                }
                m.revision += 1;
                m.closing = Some(m.revision);
                Self::put_mailbox(&mut t, &plane.mbx_id, &m)?;
                any = true;
            }
        }
        if any {
            txn.commit()?;
        }
        Ok(())
    }

    /// The VM hasn't these app passwords (§7). None becomes active again: made anew instead.
    pub fn app_passwords_lost(&self, mbx_id: &str, mailbox_id: &str, tags: &[&str]) -> Result<()> {
        self.edit_mailbox(mbx_id, mailbox_id, |m| {
            let mut any = None;
            for p in &mut m.passwords {
                if p.state == AppPasswordState::Active && tags.contains(&p.tag.as_str()) {
                    p.state = AppPasswordState::Lost;
                    any = Some(());
                }
            }
            any
        })?;
        Ok(())
    }

    /// Write a row that `edit` changed, which the VM needn't hear of.
    fn edit_mailbox(
        &self,
        mbx_id: &str,
        mailbox_id: &str,
        edit: impl FnOnce(&mut Mailbox) -> Option<()>,
    ) -> Result<bool> {
        let txn = self.db.begin_write()?;
        {
            let mut t = txn.open_table(MAILBOXES)?;
            let Some(mut m) = Self::mailbox_by_id_in(&t, mbx_id, mailbox_id)? else {
                return Ok(false);
            };
            if edit(&mut m).is_none() {
                return Ok(false);
            }
            Self::put_mailbox(&mut t, mbx_id, &m)?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// A setup link for the mailbox at `address`, with this secret; an earlier one ends.
    pub fn offer_mailbox_setup(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        secret: &str,
        now: u64,
    ) -> Result<Refusable<Mailbox>> {
        let none = StorageInUse::default();
        self.edit_mailboxes(project_id, by, "invite", none, now, |b| {
            b.offer_setup(address, secret, now)
        })
    }

    /// End the setup link of the mailbox at `address`, and say whether one was open. `false` too for
    /// one that was spent first: its password may be on its way still. If none comes of it, the
    /// link doesn't come back ([`Self::unspend_mailbox_setup`]).
    pub fn cancel_mailbox_setup(
        &self,
        project_id: &str,
        by: By,
        address: &str,
        now: u64,
    ) -> Result<Refusable<bool>> {
        let mut open = false;
        let none = StorageInUse::default();
        let done = self.edit_mailboxes(project_id, by, "cancel setup link", none, now, |b| {
            let i = b.find(address)?;
            open = b.rows[i].open_setup(now).is_some();
            b.rows[i].withdraw_setup();
            Ok(i)
        })?;
        Ok(done.map(|_| open))
    }

    /// The link's mailbox, if it would be taken now.
    fn setup_link_in(
        txn: &impl ReadTxn,
        mbx_id: &str,
        mailbox_id: &str,
        secret: &str,
        now: u64,
    ) -> Result<Option<(Mailbox, SpentLink)>> {
        let presented = hashed(secret);
        let plane = Self::plane_named_in(txn, mbx_id)?;
        let Some(plane) = plane.filter(|p| p.state == PlaneState::On) else {
            return Ok(None);
        };
        let row = Self::mailbox_by_id_in(&txn.read_table(MAILBOXES)?, mbx_id, mailbox_id)?;
        let Some(m) = row.filter(|m| m.state == MailboxState::Active) else {
            return Ok(None);
        };
        let Some(link) = m.open_setup(now).cloned() else {
            return Ok(None);
        };
        // Both are hashes, so how long this takes says nothing of the secret; kept constant anyway.
        let (a, b) = (presented.as_bytes(), link.secret_sha256.as_bytes());
        let same = a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0;
        let spent = SpentLink {
            project_id: plane.project_id,
            tenant_id: plane.tenant_id,
            link,
        };
        Ok(same.then_some((m, spent)))
    }

    /// Whether a setup link would be taken now, and then whether its mailbox can have a password, as
    /// far as is known here: a look, which writes nothing. `None` as for [`Self::spend_mailbox_setup`].
    pub fn mailbox_setup_waits(
        &self,
        mbx_id: &str,
        mailbox_id: &str,
        secret: &str,
        now: u64,
    ) -> Result<Option<Refusable<()>>> {
        let txn = self.db.begin_read()?;
        let link = Self::setup_link_in(&txn, mbx_id, mailbox_id, secret, now)?;
        Ok(link.map(|(m, _)| {
            m.can_have_password()?;
            match m.vm_account_id {
                Some(_) => Ok(()),
                None => Err(MailboxRefusal::NotReady),
            }
        }))
    }

    /// Take a setup link: of any number that come at once with the right secret, one gets it.
    /// `None` for a wrong one, a spent one, an expired one and one whose mailbox or plane isn't
    /// there or may not be used: whoever asks learns nothing of which.
    pub fn spend_mailbox_setup(
        &self,
        mbx_id: &str,
        mailbox_id: &str,
        secret: &str,
        now: u64,
    ) -> Result<Option<SpentLink>> {
        // First without the write transaction, which every customer waits for and any stranger
        // could keep taking.
        let waits = self.mailbox_setup_waits(mbx_id, mailbox_id, secret, now)?;
        if waits.is_none() {
            return Ok(None);
        }
        let txn = self.db.begin_write()?;
        let Some((mut m, spent)) = Self::setup_link_in(&txn, mbx_id, mailbox_id, secret, now)?
        else {
            return Ok(None);
        };
        m.setup = None;
        Self::put_mailbox(&mut txn.open_table(MAILBOXES)?, mbx_id, &m)?;
        let mut e = super::mailbox_plane::entry(now, "setup link", "use setup link");
        e.address = m.address;
        Self::log_mailbox_change_in(&txn, mbx_id, e)?;
        txn.commit()?;
        Ok(Some(spent))
    }

    /// Nobody got a password for `link`: it can be used again, unless there was a newer one or the
    /// mailbox was closed meanwhile.
    pub fn unspend_mailbox_setup(
        &self,
        mbx_id: &str,
        mailbox_id: &str,
        link: &SetupLink,
    ) -> Result<bool> {
        self.edit_mailbox(mbx_id, mailbox_id, |m| {
            let last = m.setup.is_none() && m.setups == link.number;
            (last && m.state == MailboxState::Active).then(|| m.setup = Some(link.clone()))
        })
    }
}
