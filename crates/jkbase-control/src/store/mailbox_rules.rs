//! The rules a project's mailboxes keep (docs/managed-mailboxes-design.md §5.2, §8.1), on its rows
//! in memory. [`super::mailboxes`] reads them and writes what changed, in one transaction.
//!
//! **`postmaster@` and `abuse@` always reach somebody** (RFC 2142): whoever first has an address on
//! a domain holds them as aliases. They can be moved, but not dropped while the domain is in use;
//! deleting their holder moves them to another mailbox there.
//!
//! **Not so on the platform's own domain** (§9), where a name can speak for the platform and prove to
//! a certificate authority that one owns the domain: there [`OFFICIAL_NAMES`] are an operator's to
//! give, and nothing here gives or moves one by itself.

use super::mailbox_vm::disk_mib_for;
use super::*;
use jkbase_common::mail_address::canonical_address;
use jkbase_common::storage::StorageInUse;
use std::collections::{BTreeSet, HashSet};

/// Aliases that every domain with a mailbox must have.
const ROLES: [&str; 2] = ["postmaster", "abuse"];

/// On the platform's own domain, in the way of addresses: only an operator gives these.
pub const OFFICIAL_NAMES: [&str; 7] = [
    "admin",
    "administrator",
    "hostmaster",
    "webmaster",
    "postmaster",
    "abuse",
    "security",
];

/// Who changes mailboxes, and which domain is the platform's own. The domain is known by its name
/// and not by the grant, so what happens while nobody holds it keeps to its rules too.
#[derive(Debug, Clone, Copy)]
pub struct By<'a> {
    pub tenant_id: &'a str,
    pub platform_domain: &'a str,
    /// The request came with the operator's token too.
    pub operator: bool,
    /// This may be the first mailbox of all: an operator asks for it, and the edge that runs can do
    /// mailboxes. The file its need is mirrored in ([`Store::add_need`]).
    pub first: Option<&'a std::path::Path>,
}

fn domain_of(address: &str) -> &str {
    address.rsplit_once('@').map_or("", |(_, d)| d)
}

fn is_role(address: &str) -> bool {
    address
        .rsplit_once('@')
        .is_some_and(|(l, _)| ROLES.contains(&l))
}

/// Why a change was refused. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxRefusal {
    ProjectGone,
    NotApproved,
    NotEnabled,
    NotFound,
    /// Not an address a mailbox can have.
    BadAddress(String),
    /// Its domain isn't a verified mail domain of this project.
    NotOurDomain(String),
    /// Another mailbox of the project has it, a deleted one included.
    Taken(String),
    /// It exists, with another quota.
    Exists,
    /// It is deleted: only [`Store::restore_mailbox`] changes it.
    Deleted,
    /// Too late to bring back.
    PurgeDue,
    TooMany(usize),
    /// The deleted ones that still wait for their purge.
    TooManyDeleted,
    TooManyAliases,
    QuotaRange,
    /// With a mail disk of `mail_disk` beside what else it has, `elsewhere`, the project would be
    /// over its storage quota, `max`.
    OverStorage {
        mail_disk: u64,
        elsewhere: u64,
        max: u64,
    },
    /// A name on the platform's own domain that only an operator gives.
    OperatorOnly(String),
    /// The store doesn't need mailboxes yet, and [`By::first`] doesn't say that it may.
    First,
    /// The address must reach somebody while the domain has other addresses: move it first.
    RoleNeeded(String),
    /// Nobody can get into a suspended one.
    Suspended,
    /// The mail server hasn't made it yet.
    NotReady,
    BadPasswordName,
    TooManyPasswords,
    NoSuchPassword,
    /// Written by a newer binary.
    Unknown,
}

pub(super) type Refusable<T> = std::result::Result<T, MailboxRefusal>;

/// The canonical form of an address a mailbox may have. Narrower than what Phase 1 receives: no
/// `+`, which marks a tag, and nothing a mail client or the VM could read in another way.
fn mailbox_address(address: &str) -> Refusable<String> {
    canonical_address(address)
        .filter(|a| {
            a.rsplit_once('@').is_some_and(|(local, _)| {
                local
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            })
        })
        .ok_or_else(|| MailboxRefusal::BadAddress(address.chars().take(320).collect()))
}

impl Mailbox {
    fn live(&self) -> bool {
        self.state != MailboxState::Deleted
    }

    /// Every state in it can be written back as it was; a newer binary's would be lost.
    pub fn known(&self) -> bool {
        let password = |p: &AppPassword| p.state != AppPasswordState::Unknown;
        self.state != MailboxState::Unknown && self.passwords.iter().all(password)
    }

    /// Its domains, but for those where it only holds a role.
    fn domains(&self) -> BTreeSet<&str> {
        std::iter::once(&self.address)
            .chain(self.aliases.iter().filter(|a| !is_role(a)))
            .map(|a| domain_of(a))
            .collect()
    }
}

/// A plane's mailboxes with what the rules need to know, read in the transaction that writes them.
pub(super) struct Book<'a> {
    pub(super) by: By<'a>,
    pub(super) plane: &'a MailboxPlane,
    pub(super) storage_max: u64,
    pub(super) storage: StorageInUse,
    /// The project's verified mail domains.
    pub(super) ready: HashSet<String>,
    pub(super) rows: Vec<Mailbox>,
}

impl MailboxChange {
    /// More addresses than a mailbox can have, each way. Asked before the write transaction, which
    /// every other customer waits for.
    pub(super) fn too_long(&self) -> bool {
        let max = Store::MAX_MAILBOX_ADDRESSES;
        self.add_aliases.len() > max || self.remove_aliases.len() > max
    }
}

impl Book<'_> {
    fn on_platform(&self, address: &str) -> bool {
        domain_of(address) == self.by.platform_domain
    }

    /// `address` is about to be given to a mailbox.
    fn check_official(&self, address: &str) -> Refusable<()> {
        let local = address.rsplit_once('@').map_or("", |(l, _)| l);
        if self.on_platform(address) && OFFICIAL_NAMES.contains(&local) && !self.by.operator {
            return Err(MailboxRefusal::OperatorOnly(address.into()));
        }
        Ok(())
    }

    pub(super) fn find(&self, address: &str) -> Refusable<usize> {
        let address = mailbox_address(address)?;
        self.rows
            .iter()
            .position(|m| m.address == address)
            .ok_or(MailboxRefusal::NotFound)
    }

    /// As [`Self::find`], for a mailbox that is there to be changed.
    pub(super) fn find_live(&self, address: &str) -> Refusable<usize> {
        let i = self.find(address)?;
        match self.rows[i].state {
            MailboxState::Active | MailboxState::Suspended => Ok(i),
            MailboxState::Deleted => Err(MailboxRefusal::Deleted),
            MailboxState::Unknown => Err(MailboxRefusal::Unknown),
        }
    }

    fn check_domain(&self, address: &str) -> Refusable<()> {
        let domain = domain_of(address);
        if self.ready.contains(domain) {
            Ok(())
        } else {
            Err(MailboxRefusal::NotOurDomain(domain.into()))
        }
    }

    fn check_room_for_one(&self) -> Refusable<()> {
        if self.rows.iter().filter(|m| m.live()).count() >= self.plane.max_mailboxes {
            return Err(MailboxRefusal::TooMany(self.plane.max_mailboxes));
        }
        Ok(())
    }

    /// `quota` for the mailbox at `i`, or a new one. What counts is the mail disk at the size it
    /// must have for all of them ([`disk_mib_for`]), or has already, whichever is more. Deleted
    /// mailboxes count: they are still on it and may come back. What needs no larger disk than was
    /// granted passes in a project over its quota too, or it could never get back under it.
    fn check_quota(&self, i: Option<usize>, quota: u64) -> Refusable<()> {
        if !(Store::MIN_MAILBOX_QUOTA..=Store::MAX_MAILBOX_QUOTA).contains(&quota) {
            return Err(MailboxRefusal::QuotaRange);
        }
        let quotas = |new: Option<u64>| {
            let others = self.rows.iter().enumerate();
            let others = others.filter(move |(j, _)| new.is_none() || Some(*j) != i);
            others.map(|(_, m)| m.quota_bytes).chain(new)
        };
        let disk = |new| {
            let bytes = disk_mib_for(quotas(new)).and_then(|mib| mib.checked_mul(1 << 20));
            bytes.unwrap_or(u64::MAX).max(self.storage.mail_disk)
        };
        let (mail_disk, elsewhere) = (disk(Some(quota)), self.storage.elsewhere);
        let max = self.storage_max;
        if mail_disk > disk(None) && elsewhere.saturating_add(mail_disk) > max {
            return Err(MailboxRefusal::OverStorage {
                mail_disk,
                elsewhere,
                max,
            });
        }
        Ok(())
    }

    /// Whoever isn't gone and has `address`.
    fn holder(&self, address: &str) -> Option<usize> {
        self.rows.iter().position(|m| m.live() && m.has(address))
    }

    /// Give `role` to the mailbox at `i`, from whoever has it.
    fn move_role(&mut self, i: usize, role: String) {
        for m in &mut self.rows {
            m.aliases.retain(|a| *a != role);
        }
        self.rows[i].aliases.push(role);
    }

    /// The mailbox at `i` gets the roles of its domains that nobody there has.
    fn give_roles(&mut self, i: usize) {
        let domains = self.rows[i].domains();
        let roles: Vec<String> = domains
            .iter()
            .filter(|d| **d != self.by.platform_domain)
            .flat_map(|d| ROLES.map(|r| format!("{r}@{d}")))
            .collect();
        for role in roles {
            if self.holder(&role).is_none() {
                self.move_role(i, role);
            }
        }
    }

    /// Another live mailbox with an address on `domain`: before all one that this build can write,
    /// then one that somebody reads, then one whose main address is there.
    fn neighbour(&self, i: usize, domain: &str) -> Option<usize> {
        (0..self.rows.len())
            .filter(|j| {
                let m = &self.rows[*j];
                *j != i && m.live() && m.domains().contains(domain)
            })
            .min_by_key(|j| {
                let m = &self.rows[*j];
                let read = m.state == MailboxState::Active;
                (!m.known(), !read, domain_of(&m.address) != domain)
            })
    }

    pub(super) fn add(&mut self, address: &str, quota: Option<u64>, now: u64) -> Refusable<usize> {
        let address = mailbox_address(address)?;
        if is_role(&address) {
            return Err(MailboxRefusal::BadAddress(address));
        }
        if let Some(i) = self.rows.iter().position(|m| m.address == address) {
            let m = &self.rows[i];
            return match m.state {
                MailboxState::Deleted => Err(MailboxRefusal::Deleted),
                _ if quota.is_some_and(|q| q != m.quota_bytes) => Err(MailboxRefusal::Exists),
                _ => Ok(i),
            };
        }
        self.check_domain(&address)?;
        self.check_official(&address)?;
        if self.rows.iter().any(|m| m.has(&address)) {
            return Err(MailboxRefusal::Taken(address));
        }
        self.check_room_for_one()?;
        if self.rows.len() >= 2 * self.plane.max_mailboxes {
            return Err(MailboxRefusal::TooManyDeleted);
        }
        let quota = quota.unwrap_or(Store::DEFAULT_MAILBOX_QUOTA);
        self.check_quota(None, quota)?;
        self.rows.push(Mailbox {
            id: auth::generate_mailbox_id("mb"),
            address,
            aliases: Vec::new(),
            quota_bytes: quota,
            used_bytes: 0,
            queued_bytes: 0,
            used_unix: None,
            state: MailboxState::Active,
            deleted_unix: None,
            undeleted: None,
            was_suspended: false,
            vm_account_id: None,
            refused: false,
            passwords: Vec::new(),
            closing: None,
            setup: None,
            setups: 0,
            revision: 0,
            applied: 0,
            created_unix: now,
        });
        let i = self.rows.len() - 1;
        self.give_roles(i);
        Ok(i)
    }

    pub(super) fn change(&mut self, address: &str, c: &MailboxChange) -> Refusable<usize> {
        let i = self.find_live(address)?;
        if let Some(q) = c.quota_bytes.filter(|q| *q != self.rows[i].quota_bytes) {
            self.check_quota(Some(i), q)?;
            self.rows[i].quota_bytes = q;
        }
        if let Some(s) = c.suspended {
            self.rows[i].state = if s {
                MailboxState::Suspended
            } else {
                MailboxState::Active
            };
        }
        let mut dropped_roles = Vec::new();
        for alias in &c.remove_aliases {
            let alias = mailbox_address(alias)?;
            let aliases = &mut self.rows[i].aliases;
            let before = aliases.len();
            aliases.retain(|a| *a != alias);
            if aliases.len() < before && is_role(&alias) && !self.on_platform(&alias) {
                dropped_roles.push(alias);
            }
        }
        for alias in &c.add_aliases {
            let alias = mailbox_address(alias)?;
            if self.rows[i].aliases.contains(&alias) {
                continue;
            }
            self.check_domain(&alias)?;
            self.check_official(&alias)?;
            if is_role(&alias) {
                self.move_role(i, alias);
            } else if self.rows.iter().any(|m| m.has(&alias)) {
                return Err(MailboxRefusal::Taken(alias));
            } else {
                self.rows[i].aliases.push(alias);
            }
        }
        let own = self.rows[i].aliases.iter().filter(|a| !is_role(a)).count();
        if own > Store::MAX_MAILBOX_ALIASES {
            return Err(MailboxRefusal::TooManyAliases);
        }
        if !c.add_aliases.is_empty() && self.rows[i].aliases.len() > Store::MAX_MAILBOX_ADDRESSES {
            return Err(MailboxRefusal::TooManyAliases);
        }
        for role in dropped_roles {
            let domain = domain_of(&role);
            let used = self
                .rows
                .iter()
                .any(|m| m.live() && m.domains().contains(domain));
            if used && self.holder(&role).is_none() {
                return Err(MailboxRefusal::RoleNeeded(role));
            }
        }
        self.give_roles(i);
        Ok(i)
    }

    pub(super) fn delete(&mut self, address: &str, now: u64) -> Refusable<usize> {
        let i = match self.find_live(address) {
            // Again: the date of the purge stays.
            Err(MailboxRefusal::Deleted) => return self.find(address),
            r => r?,
        };
        // Its roles go to who is left there. Asking first would leave a project that may only
        // delete unable to.
        let mut roles = self.rows[i].aliases.clone();
        roles.retain(|a| is_role(a) && !self.on_platform(a));
        for role in roles {
            if let Some(j) = self.neighbour(i, domain_of(&role)) {
                self.move_role(j, role);
            }
        }
        let m = &mut self.rows[i];
        m.was_suspended = m.state == MailboxState::Suspended;
        m.state = MailboxState::Deleted;
        // Later than the last, whatever the clock says.
        let after = m.undeleted.map_or(0, |n| n.saturating_add(1));
        m.deleted_unix = Some(now.max(after));
        Ok(i)
    }

    pub(super) fn restore(&mut self, address: &str, now: u64) -> Refusable<usize> {
        match self.find_live(address) {
            Err(MailboxRefusal::Deleted) => {}
            r => return r,
        }
        let i = self.find(address)?;
        if self.plane.purge_due(&self.rows[i], now) {
            return Err(MailboxRefusal::PurgeDue);
        }
        self.check_room_for_one()?;
        let m = &mut self.rows[i];
        m.state = if m.was_suspended {
            MailboxState::Suspended
        } else {
            MailboxState::Active
        };
        m.was_suspended = false;
        m.undeleted = m.deleted_unix.take();
        self.give_roles(i);
        Ok(i)
    }
}
