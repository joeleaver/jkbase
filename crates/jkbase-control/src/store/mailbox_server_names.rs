//! Readable names for a project's mail servers, beside the random one that always works
//! (docs/managed-mailboxes-design.md §4.1): `mail.example.com` under a verified mail domain of the
//! project, or `imap.` and `smtp.<platform>` for the project that has the platform's own.
//!
//! **Whether a name leads to a project is decided here at each question, never stored:** a domain
//! that is gone, or somebody else's, ends it in the same transaction.
//!
//! **A name that ever worked stays tied to the mail it was used with.** Programs set up with it go
//! on sending their passwords there; so no other project gets it while that mail exists, unless its
//! own project gives it up.

use super::mail_domains::{Binding, binding_in, decode, unreadable_row};
use super::mailbox_plane::entry;
use super::txn::ReadTxn;
use super::*;
use jkbase_common::mail_names::{PLATFORM_IMAP, PLATFORM_SMTP};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerName {
    /// On the platform's own domain: `imap`, which stands for `smtp` as well.
    pub label: String,
    /// The mail domain.
    pub domain: String,
    /// The plane it was set for.
    pub mbx_id: String,
    pub created_unix: u64,
    /// Public DNS has led here: programs may be set up with it.
    #[serde(default)]
    pub used: bool,
    /// Taken away by its project, and kept for the sake of those programs.
    #[serde(default)]
    pub removed: bool,
}

impl ServerName {
    pub fn name(&self) -> String {
        format!("{}.{}", self.label, self.domain)
    }
}

/// Why a name leads nowhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameBar {
    Removed,
    /// Its plane is gone, or its project isn't approved for mail.
    NoMail,
    /// The domain isn't a verified mail domain of the project now.
    NoDomain,
    /// A website has the name.
    Website,
}

/// A name that leads to a project's mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leading {
    pub name: ServerName,
    pub plane: MailboxPlane,
    /// On the platform's own domain.
    pub platform: bool,
}

/// Outcome of [`Store::set_mailbox_server_name`].
#[derive(Debug, PartialEq, Eq)]
pub enum NameSet {
    Set(ServerName),
    ProjectGone,
    NotEnabled,
    /// It isn't one label in front of a verified mail domain of the project.
    NoDomain,
    /// On the platform's own domain only the two.
    PlatformOnly,
    /// A website has it: this verified address.
    Website(String),
    /// The domain has this one already.
    Another(String),
    /// Programs of another project's mail may still use it.
    Held,
    TooMany,
}

/// Outcome of [`Store::remove_mailbox_server_name`].
#[derive(Debug, PartialEq, Eq)]
pub enum NameRemoved {
    /// Kept for its project alone.
    Kept,
    /// Free for anyone who has the domain.
    Freed,
    ProjectGone,
    NotFound,
}

/// `{domain}|{label}`, so that a domain's names lie together. `None`: not a name that can be one.
fn key(name: &str) -> Option<String> {
    let (label, domain) = name.split_once('.')?;
    let ldh = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    let plain = !label.is_empty() && label.len() <= 63 && label.bytes().all(ldh);
    let plain = plain && !label.starts_with('-') && !label.ends_with('-');
    (plain && domain.contains('.') && name.len() <= 253).then(|| format!("{domain}|{label}"))
}

type Bars<T> = std::result::Result<T, NameBar>;

impl Store {
    /// Names tied to one plane under one domain. Each can cost a certificate.
    pub const MAX_SERVER_NAMES_PER_DOMAIN: usize = 5;

    fn server_name_in(txn: &impl ReadTxn, key: &str) -> Result<Option<ServerName>> {
        let names = txn.read_table(MAILBOX_SERVER_NAMES)?;
        let row = names.get(key)?;
        row.map(|v| decode(v.value())).transpose()
    }

    /// Every readable name, or those under `domain`.
    fn server_names_in(txn: &impl ReadTxn, domain: Option<&str>) -> Result<Vec<ServerName>> {
        let names = txn.read_table(MAILBOX_SERVER_NAMES)?;
        // `|` then `}`: the next byte.
        let rows = match domain {
            Some(d) => names.range(format!("{d}|").as_str()..format!("{d}}}").as_str())?,
            None => names.range::<&str>(..)?,
        };
        let mut out = Vec::new();
        for e in rows {
            let (k, v) = e?;
            match decode(v.value()) {
                Ok(n) => out.push(n),
                Err(e) => unreadable_row("mailbox server name", k.value(), &e),
            }
        }
        Ok(out)
    }

    /// How `domain` is `project`'s to have mail names under, if it is.
    fn names_domain_in(
        txn: &impl ReadTxn,
        domain: &str,
        plane: &MailboxPlane,
    ) -> Result<Option<Binding>> {
        let mail = txn.read_table(MAIL_DOMAINS)?;
        let Some(row) = mail.get(domain)? else {
            return Ok(None);
        };
        let md: MailDomain = decode(row.value())?;
        if md.status != MailDomainStatus::Verified
            || md.project_id != plane.project_id
            || md.tenant_id != plane.tenant_id
        {
            return Ok(None);
        }
        let (domains, projects) = (txn.read_table(DOMAINS)?, txn.read_table(PROJECTS)?);
        let binding = binding_in(&domains, &projects, &md)?;
        Ok(matches!(binding, Binding::Bound | Binding::Platform).then_some(binding))
    }

    /// The verified website address that has `name`: the name itself, whoever's it is, or another
    /// owner's wildcard over it. One that isn't verified proves nothing and blocks nothing.
    fn website_at_in(txn: &impl ReadTxn, name: &str, tenant_id: &str) -> Result<Option<String>> {
        let active = |r: &DomainRecord| r.status == DomainStatus::Active;
        if let Some(row) = txn.read_table(DOMAINS)?.get(name)?
            && active(&decode(row.value())?)
        {
            return Ok(Some(name.to_string()));
        }
        let parent = name.split_once('.').map_or("", |(_, p)| p);
        let over = format!("{}{parent}", jkbase_common::routing::WILDCARD_PREFIX);
        if let Some(row) = txn.read_table(WILDCARD_DOMAINS)?.get(over.as_str())? {
            let row: DomainRecord = decode(row.value())?;
            if active(&row) && row.tenant_id != tenant_id {
                return Ok(Some(over));
            }
        }
        Ok(None)
    }

    fn leads_in(txn: &impl ReadTxn, name: ServerName) -> Result<Bars<Leading>> {
        if name.removed {
            return Ok(Err(NameBar::Removed));
        }
        let Some(plane) = Self::plane_named_in(txn, &name.mbx_id)? else {
            return Ok(Err(NameBar::NoMail));
        };
        let Some(binding) = Self::names_domain_in(txn, &name.domain, &plane)? else {
            return Ok(Err(NameBar::NoDomain));
        };
        let platform = binding == Binding::Platform;
        // On the platform's domain no website is asked about: its labels are never a customer's.
        if !platform && Self::website_at_in(txn, &name.name(), &plane.tenant_id)?.is_some() {
            return Ok(Err(NameBar::Website));
        }
        Ok(Ok(Leading {
            name,
            plane,
            platform,
        }))
    }

    /// What a mail program's TLS name leads to, if it is a readable one. Asked with any name a
    /// stranger sends.
    pub fn mailbox_server_name(&self, name: &str) -> Result<Option<Leading>> {
        let Some(k) = key(name) else {
            return Ok(None);
        };
        let txn = self.db.begin_read()?;
        if let Some(row) = Self::server_name_in(&txn, &k)? {
            return Ok(Self::leads_in(&txn, row)?.ok());
        }
        // `smtp.<platform>` goes by the row of `imap.`; `smtp.` of a customer's domain never does.
        let Some(domain) = k.strip_suffix(&format!("|{PLATFORM_SMTP}")) else {
            return Ok(None);
        };
        let Some(row) = Self::server_name_in(&txn, &format!("{domain}|{PLATFORM_IMAP}"))? else {
            return Ok(None);
        };
        Ok(Self::leads_in(&txn, row)?.ok().filter(|l| l.platform))
    }

    /// Whether `name` is tied to anyone's mail, leading there or not.
    pub fn server_name_kept(&self, name: &str) -> Result<bool> {
        let Some(k) = key(name) else {
            return Ok(false);
        };
        Ok(Self::server_name_in(&self.db.begin_read()?, &k)?.is_some())
    }

    /// Every name that leads somewhere.
    pub fn leading_server_names(&self) -> Result<Vec<Leading>> {
        self.leading(None)
    }

    /// The one that `domain` has, if it leads somewhere.
    pub fn server_name_of_domain(&self, domain: &str) -> Result<Option<Leading>> {
        Ok(self.leading(Some(domain))?.into_iter().next())
    }

    fn leading(&self, domain: Option<&str>) -> Result<Vec<Leading>> {
        let txn = self.db.begin_read()?;
        let mut out = Vec::new();
        for name in Self::server_names_in(&txn, domain)? {
            let called = name.name();
            match Self::leads_in(&txn, name) {
                Ok(leads) => out.extend(leads),
                // One bad row isn't to end the others.
                Err(e) => unreadable_row("mailbox server name", &called, &e),
            }
        }
        Ok(out)
    }

    /// The names tied to a plane, each with what it leads to or why not.
    pub fn mailbox_server_names(&self, mbx_id: &str) -> Result<Vec<(ServerName, Bars<Leading>)>> {
        let txn = self.db.begin_read()?;
        let all = Self::server_names_in(&txn, None)?;
        let own = all.into_iter().filter(|n| n.mbx_id == mbx_id);
        own.map(|n| Ok((n.clone(), Self::leads_in(&txn, n)?)))
            .collect()
    }

    /// Give the project's mail servers `name`, which is normalized. Whether DNS leads here is
    /// another matter.
    pub fn set_mailbox_server_name(
        &self,
        project_id: &str,
        tenant_id: &str,
        name: &str,
        now: u64,
    ) -> Result<NameSet> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(NameSet::ProjectGone);
        }
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(NameSet::NotEnabled);
        };
        let Some((label, domain)) = key(name).and(name.split_once('.')) else {
            return Ok(NameSet::NoDomain);
        };
        let Some(binding) = Self::names_domain_in(&txn, domain, &plane)? else {
            return Ok(NameSet::NoDomain);
        };
        let platform = binding == Binding::Platform;
        let label = match label {
            PLATFORM_IMAP | PLATFORM_SMTP if platform => PLATFORM_IMAP,
            _ if platform => return Ok(NameSet::PlatformOnly),
            l => l,
        };
        if !platform && let Some(at) = Self::website_at_in(&txn, name, tenant_id)? {
            return Ok(NameSet::Website(at));
        }
        let under = Self::server_names_in(&txn, Some(domain))?;
        let own = |n: &&ServerName| n.mbx_id == plane.mbx_id;
        if let Some(other) = under
            .iter()
            .filter(own)
            .find(|n| !n.removed && n.label != label)
        {
            return Ok(NameSet::Another(other.name()));
        }
        let had = under.iter().find(|n| n.label == label);
        if let Some(n) = had.filter(|n| !own(n) && n.used)
            && Self::plane_by_id_in(&txn, &n.mbx_id)?.is_some()
        {
            return Ok(NameSet::Held);
        }
        let mine = had.filter(own);
        if mine.is_none() && under.iter().filter(own).count() >= Self::MAX_SERVER_NAMES_PER_DOMAIN {
            return Ok(NameSet::TooMany);
        }
        if let Some(n) = mine.filter(|n| !n.removed) {
            return Ok(NameSet::Set(n.clone()));
        }
        let row = ServerName {
            label: label.into(),
            domain: domain.into(),
            mbx_id: plane.mbx_id.clone(),
            created_unix: now,
            // The platform's two answer from the first moment, by its wildcard.
            used: platform || mine.is_some_and(|n| n.used),
            removed: false,
        };
        Self::put_server_name_in(&txn, &row)?;
        let mut e = entry(now, tenant_id, "server name set");
        e.detail = row.name();
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, e)?;
        txn.commit()?;
        Ok(NameSet::Set(row))
    }

    fn put_server_name_in(txn: &redb::WriteTransaction, row: &ServerName) -> Result<()> {
        let k = key(&row.name()).context("not a server name")?;
        let mut names = txn.open_table(MAILBOX_SERVER_NAMES)?;
        names.insert(k.as_str(), serde_json::to_vec(row)?.as_slice())?;
        Ok(())
    }

    /// Public DNS leads here: from now on programs may be set up with `name`. **Before** its
    /// certificate is asked for. `false`: it leads nowhere any more.
    pub fn note_server_name_used(&self, name: &str) -> Result<bool> {
        let Some(k) = key(name) else {
            return Ok(false);
        };
        let txn = self.db.begin_write()?;
        let Some(mut row) = Self::server_name_in(&txn, &k)? else {
            return Ok(false);
        };
        if Self::leads_in(&txn, row.clone())?.is_err() {
            return Ok(false);
        }
        if !row.used {
            row.used = true;
            Self::put_server_name_in(&txn, &row)?;
            txn.commit()?;
        }
        Ok(true)
    }

    /// Take `name` from the project's mail servers. One that was used stays tied to its mail,
    /// unless `release`: then whoever has the domain can have it, and the passwords that old
    /// programs still send to it.
    pub fn remove_mailbox_server_name(
        &self,
        project_id: &str,
        tenant_id: &str,
        name: &str,
        release: bool,
        now: u64,
    ) -> Result<NameRemoved> {
        let txn = self.db.begin_write()?;
        if !Self::project_owned_in(&txn, project_id, tenant_id)? {
            return Ok(NameRemoved::ProjectGone);
        }
        let (Some(plane), Some(k)) = (Self::plane_bound_in(&txn, project_id)?, key(name)) else {
            return Ok(NameRemoved::NotFound);
        };
        let row = Self::server_name_in(&txn, &k)?.filter(|n| n.mbx_id == plane.mbx_id);
        let Some(mut row) = row else {
            return Ok(NameRemoved::NotFound);
        };
        let keep = row.used && !release;
        if keep {
            if row.removed {
                return Ok(NameRemoved::Kept);
            }
            row.removed = true;
            Self::put_server_name_in(&txn, &row)?;
        } else {
            txn.open_table(MAILBOX_SERVER_NAMES)?.remove(k.as_str())?;
        }
        let what = match keep {
            true => "server name removed",
            false => "server name given up",
        };
        let mut e = entry(now, tenant_id, what);
        e.detail = row.name();
        Self::log_mailbox_change_in(&txn, &plane.mbx_id, e)?;
        txn.commit()?;
        Ok(match keep {
            true => NameRemoved::Kept,
            false => NameRemoved::Freed,
        })
    }

    /// With the plane go its passwords, and so what its names were kept for.
    pub(super) fn drop_server_names_in(txn: &redb::WriteTransaction, mbx_id: &str) -> Result<()> {
        // One that can't be read is kept: it may be anybody's.
        txn.open_table(MAILBOX_SERVER_NAMES)?
            .retain(|_, v| decode::<ServerName>(v).map_or(true, |n| n.mbx_id != mbx_id))?;
        Ok(())
    }
}
