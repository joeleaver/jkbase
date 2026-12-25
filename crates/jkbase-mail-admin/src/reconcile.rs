//! Brings one mail server in line with the host's mailboxes. **It can stop at any call and be run
//! again:** it keeps nothing, but looks at what is there and does what is missing.
//!
//! **Whose an account is, its description says** ([`tag`]): the host's id of the mailbox, which is
//! never used twice. An address alone proves it only for an account whose description names no
//! mailbox: one that names another may hold that one's mail, as when the host's store was put back
//! from an older copy.
//!
//! **Mail is destroyed only on the host's record:** a mailbox whose time is up, or one that was
//! purged before. Of any other account the host doesn't know, only signing in is taken away.

use crate::client::{Client, Dial, Error};
use crate::ops::{Account, Domain, Fields, Op, Permissions};
use jkbase_common::mailbox::{HOST_ACCOUNT, INTERNAL_DOMAIN, PROBE_ACCOUNT};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Open,
    /// Takes mail; nobody signs in.
    Suspended,
    /// Neither, and its addresses stay taken.
    Deleted,
    /// Its mail is to be destroyed.
    Purge,
    /// Known, but not ours to change: a newer version's.
    Leave,
}

/// A mailbox as the host's table has it.
#[derive(Debug, Clone)]
pub struct Wanted {
    /// The host's id, never used twice.
    pub id: String,
    pub address: String,
    pub aliases: Vec<String>,
    pub quota_bytes: u64,
    pub access: Access,
    /// Its account, if the VM ever confirmed one.
    pub account_id: Option<String>,
    /// The VM has confirmed all of this, as far as the table knows.
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    pub id: String,
    pub used_bytes: u64,
    pub queued_bytes: u64,
}

/// What was found and done, up to where it ended. By the host's ids, and nothing the VM chose but
/// the account ids, which are checked.
#[derive(Debug, Default)]
pub struct Report {
    /// These are as the table wants them, as these accounts.
    pub applied: Vec<(String, String)>,
    /// Their accounts are destroyed, looked for and not found.
    pub gone: Vec<String>,
    /// The VM says no to these, while others work.
    pub refused: Vec<(String, String)>,
    /// They had an account once, and it wasn't there: made again, empty.
    pub remade: Vec<String>,
    /// How many accounts no mailbox is known for.
    pub strangers: usize,
    pub usage: Vec<Usage>,
    /// How many changes it made.
    pub changes: usize,
    /// It didn't get to the end.
    pub broken: Option<anyhow::Error>,
}

/// Above the host's quota, for calendars and drafts that arrive meanwhile (§5.2).
pub fn vm_quota(host_quota: u64) -> u64 {
    host_quota
        .saturating_add(host_quota / 10)
        .saturating_add(64 << 20)
}

fn tag(id: &str) -> String {
    format!("jkbase {id}")
}

/// The mailbox an account's description names, known or not.
fn tagged(account: &Account) -> Option<&str> {
    let id = account.description.as_deref()?.strip_prefix("jkbase ")?;
    let hex = id.strip_prefix("mb-")?;
    (hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

fn closed(access: Access) -> &'static [&'static str] {
    match access {
        Access::Deleted | Access::Purge => {
            &["authenticate", "emailReceive", "calendarSchedulingReceive"]
        }
        Access::Suspended => &["authenticate"],
        Access::Open | Access::Leave => &[],
    }
}

/// Whether it isn't closed as a deleted one is, whatever else that takes away.
fn takes_mail(account: &Account) -> bool {
    let own = account.permissions.as_ref();
    own.and_then(|p| p.disabled.get("emailReceive")) != Some(&true)
}

fn split(address: &str) -> Result<(&str, &str), Error> {
    let parts = address.rsplit_once('@');
    parts.ok_or_else(|| Error::Refused("not an address".into()))
}

/// Make the server behind `client` match `wanted`, which is all mailboxes of its project.
/// `was_purged` says of a host's id whether that mailbox was purged; `false` when in doubt.
///
/// `wanted` must have been read before this is called, and nothing else may change this server's
/// accounts meanwhile.
pub async fn reconcile<D: Dial>(
    client: &Client<D>,
    wanted: &[Wanted],
    was_purged: impl Fn(&str) -> bool + Send + Sync,
) -> Report {
    let mut run = Run {
        client,
        wanted,
        report: Report::default(),
        domains: Vec::new(),
        accounts: Vec::new(),
        owner: HashMap::new(),
        contested: HashSet::new(),
    };
    if let Err(e) = run.all(was_purged).await {
        run.report.broken = Some(match e {
            Error::Broken(e) => e,
            refused => anyhow::anyhow!("{refused}"),
        });
    }
    run.report
}

struct Run<'a, D> {
    client: &'a Client<D>,
    wanted: &'a [Wanted],
    report: Report,
    domains: Vec<Domain>,
    /// As they are now: every change done is entered here.
    accounts: Vec<Account>,
    /// Which of `accounts` belongs to which of `wanted`.
    owner: HashMap<usize, usize>,
    /// Deleted by the table, but in use by the VM's account: see [`Run::close`].
    contested: HashSet<usize>,
}

impl<D: Dial> Run<'_, D> {
    async fn all(&mut self, was_purged: impl Fn(&str) -> bool) -> Result<(), Error> {
        self.domains = self.client.domains().await?;
        self.accounts = self.client.accounts().await?;
        let host = |a: &Account| {
            self.domain_name(&a.domain_id) == Some(INTERNAL_DOMAIN)
                && [HOST_ACCOUNT, PROBE_ACCOUNT].contains(&a.name.as_str())
        };
        if !self.accounts.iter().any(host) {
            return Err(crate::client::broken("the host's own account isn't there"));
        }
        let own: HashSet<String> = self
            .accounts
            .iter()
            .filter(|a| host(a))
            .map(|a| a.id.clone())
            .collect();
        self.accounts.retain(|a| !own.contains(&a.id));
        self.match_owners();

        // First what someone may no longer do or have, and it waits for nothing else.
        self.close().await?;
        self.strangers(was_purged).await?;
        self.purge().await?;
        self.make_domains().await?;
        self.let_go().await?;
        for i in 0..self.wanted.len() {
            let w = &self.wanted[i];
            if matches!(w.access, Access::Purge | Access::Leave) || self.contested.contains(&i) {
                continue;
            }
            match self.bring_in_line(i).await {
                Ok(account) => self.report.applied.push((w.id.clone(), account)),
                Err(Error::Refused(why)) => self.report.refused.push((w.id.clone(), why)),
                Err(e) => return Err(e),
            }
        }
        self.drop_domains().await?;
        self.measure().await
    }

    /// The domains' names by their ids: for whoever asks about each account or alias, of which a
    /// hostile VM can have many, and nothing cuts short what isn't a call.
    fn domain_names(&self) -> HashMap<&str, &str> {
        // The first of an id, as in `domain_name`.
        let domains = self.domains.iter().rev();
        domains.map(|d| (d.id.as_str(), d.name.as_str())).collect()
    }

    fn domain_name(&self, id: &str) -> Option<&str> {
        let domain = self.domains.iter().find(|d| d.id == id);
        domain.map(|d| d.name.as_str())
    }

    fn domain_id(&self, name: &str) -> Result<String, Error> {
        let domain = self.domains.iter().find(|d| d.name == name);
        domain
            .map(|d| d.id.clone())
            .ok_or_else(|| Error::Refused("its domain isn't there".into()))
    }

    /// An address as the VM keeps it: local part and domain id.
    fn place(&self, address: &str) -> Result<(String, String), Error> {
        let (local, domain) = split(address)?;
        Ok((local.into(), self.domain_id(domain)?))
    }

    fn match_owners(&mut self) {
        let names = self.domain_names();
        // By what they can be found by. Tagged ones by their tag alone.
        let (mut by_tag, mut by_id, mut by_address) =
            (HashMap::new(), HashMap::new(), HashMap::new());
        let users = self.accounts.iter().enumerate();
        for (a, account) in users.filter(|(_, a)| a.kind == "User") {
            if let Some(tag) = tagged(account) {
                by_tag.entry(tag).or_insert_with(Vec::new).push(a);
                continue;
            }
            by_id.insert(account.id.as_str(), a);
            if let Some(domain) = names.get(account.domain_id.as_str()) {
                let address = format!("{}@{domain}", account.name);
                by_address.entry(address).or_insert(a);
            }
        }
        let (mut owner, mut taken) = (HashMap::new(), HashSet::new());
        // By what proves most, for all of them, before anything weaker.
        for (i, w) in self.wanted.iter().enumerate() {
            let tagged = by_tag.get(w.id.as_str()).map_or(&[][..], Vec::as_slice);
            let known = |a: &&usize| Some(&self.accounts[**a].id) == w.account_id.as_ref();
            if let Some(a) = tagged.iter().find(known).or(tagged.first()) {
                owner.insert(i, *a);
            }
        }
        for (i, w) in self.wanted.iter().enumerate() {
            let known = w.account_id.as_deref().and_then(|id| by_id.get(id));
            if let (false, Some(a)) = (owner.contains_key(&i), known)
                && taken.insert(*a)
            {
                owner.insert(i, *a);
            }
        }
        for (i, w) in self.wanted.iter().enumerate() {
            if let (false, Some(a)) = (owner.contains_key(&i), by_address.get(&w.address))
                && taken.insert(*a)
            {
                owner.insert(i, *a);
            }
        }
        self.owner = owner;
    }

    async fn set(&mut self, a: usize, fields: Fields) -> Result<(), Error> {
        if fields.is_empty() {
            return Ok(());
        }
        let id = self.accounts[a].id.clone();
        self.client
            .change(Op::SetAccount(&id, &fields), &id)
            .await?;
        self.report.changes += 1;
        let account = &mut self.accounts[a];
        if let Some((name, domain)) = fields.name {
            (account.name, account.domain_id) = (name, domain);
        }
        if let Some(aliases) = fields.aliases {
            let alias = |(name, domain_id)| crate::ops::Alias {
                name,
                domain_id,
                enable: true,
            };
            let aliases = aliases.into_iter().map(alias).enumerate();
            account.aliases = aliases.map(|(i, a)| (i.to_string(), a)).collect();
        }
        if fields.permissions.is_some() {
            account.permissions = fields.permissions;
        }
        Ok(())
    }

    /// Take from account `a` what `without` names, if it still has it.
    async fn restrict(&mut self, a: usize, without: &[&str]) -> Result<(), Error> {
        let should = Permissions::without(without);
        if self.accounts[a].permissions.as_ref() == Some(&should) {
            return Ok(());
        }
        let fields = Fields {
            permissions: Some(should),
            ..Fields::default()
        };
        self.set(a, fields).await
    }

    /// **One whose deletion the VM confirmed, by the table, and that takes mail here, is contested:**
    /// the table is then older than the VM, put back from a copy, and the mailbox may have come back
    /// since. Nobody signs in to it, as the table says; but it isn't closed as a deleted one is, for
    /// that it isn't is all that shows this, and once it is due it would be destroyed.
    async fn close(&mut self) -> Result<(), Error> {
        for (i, w) in self.wanted.iter().enumerate() {
            let (mut without, Some(a)) = (closed(w.access), self.owner.get(&i).copied()) else {
                continue;
            };
            if without.is_empty() {
                continue;
            }
            let deleted = matches!(w.access, Access::Deleted | Access::Purge);
            if deleted && w.confirmed && takes_mail(&self.accounts[a]) {
                self.contested.insert(i);
                let why = "deleted, but it is open".to_string();
                self.report.refused.push((w.id.clone(), why));
                without = closed(Access::Suspended);
            }
            match self.restrict(a, without).await {
                // Said again, and reported, when it is brought in line.
                Ok(()) | Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Accounts no mailbox is known for.
    async fn strangers(&mut self, was_purged: impl Fn(&str) -> bool) -> Result<(), Error> {
        let known: HashSet<usize> = self.owner.values().copied().collect();
        let mut destroyed = HashSet::new();
        for a in (0..self.accounts.len()).filter(|a| !known.contains(a)) {
            let account = &self.accounts[a];
            let id = account.id.clone();
            let purged = tagged(account)
                .filter(|tag| !self.wanted.iter().any(|w| w.id == *tag))
                .is_some_and(&was_purged);
            let done = match (account.kind == "User", purged) {
                (true, true) => {
                    let done = self.client.change(Op::RemoveAccount(&id), &id).await;
                    if done.is_ok() {
                        self.report.changes += 1;
                        destroyed.insert(id);
                        continue;
                    }
                    done
                }
                // Its mail and its addresses stay, for whoever has to find out.
                (true, false) => self.restrict(a, &["authenticate"]).await,
                (false, _) => Ok(()),
            };
            self.report.strangers += 1;
            if let Err(e @ Error::Broken(_)) = done {
                return Err(e);
            }
        }
        self.forget(&destroyed);
        Ok(())
    }

    /// Accounts that are gone; the places of the others in the list change with it.
    fn forget(&mut self, destroyed: &HashSet<String>) {
        let ids: HashMap<usize, String> = (self.owner.iter())
            .map(|(i, a)| (*i, self.accounts[*a].id.clone()))
            .collect();
        self.accounts.retain(|a| !destroyed.contains(&a.id));
        let at = |id: &String| self.accounts.iter().position(|a| a.id == *id);
        self.owner = ids
            .into_iter()
            .filter_map(|(i, id)| Some((i, at(&id)?)))
            .collect();
    }

    async fn purge(&mut self) -> Result<(), Error> {
        let mut destroyed = HashSet::new();
        for (i, w) in self.wanted.iter().enumerate() {
            if w.access != Access::Purge || self.contested.contains(&i) {
                continue;
            }
            if let Some(a) = self.owner.get(&i) {
                let id = self.accounts[*a].id.clone();
                let done = self.client.change(Op::RemoveAccount(&id), &id).await;
                let gone = match done {
                    Ok(()) => self.client.is_gone(&id).await,
                    Err(e) => Err(e),
                };
                match gone {
                    Ok(true) => self.report.changes += 1,
                    Ok(false) => {
                        let why = "destroyed, but still there".to_string();
                        self.report.refused.push((w.id.clone(), why));
                        continue;
                    }
                    Err(Error::Refused(why)) => {
                        self.report.refused.push((w.id.clone(), why));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                destroyed.insert(id);
            }
            self.report.gone.push(w.id.clone());
        }
        self.forget(&destroyed);
        Ok(())
    }

    /// The domains of every address there should be.
    fn domains_needed(&self) -> BTreeSet<String> {
        let live = self.wanted.iter().filter(|w| w.access != Access::Purge);
        live.flat_map(|w| std::iter::once(&w.address).chain(&w.aliases))
            .filter_map(|a| Some(split(a).ok()?.1.to_string()))
            .collect()
    }

    async fn make_domains(&mut self) -> Result<(), Error> {
        let needed = self.domains_needed();
        // First those there are: a second name of one may be the name of another.
        for d in 0..self.domains.len() {
            let domain = &self.domains[d];
            if domain.name == INTERNAL_DOMAIN || domain.is_plain() {
                continue;
            }
            let id = domain.id.clone();
            match self.client.change(Op::PlainDomain(&id), &id).await {
                Ok(()) => self.report.changes += 1,
                Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        for name in needed {
            if self.domains.iter().any(|d| d.name == name) {
                continue;
            }
            match self.client.create(Op::AddDomain(&name)).await {
                Ok(id) => {
                    self.report.changes += 1;
                    self.domains.push(Domain::new(id, name));
                }
                // Then so are the mailboxes on it.
                Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Before anyone gets an address, whoever has it and shouldn't gives it up.
    async fn let_go(&mut self) -> Result<(), Error> {
        let mut places: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut main = HashMap::new();
        for (i, w) in self.wanted.iter().enumerate() {
            if w.access == Access::Purge {
                continue;
            }
            for address in std::iter::once(&w.address).chain(&w.aliases) {
                if let Ok(place) = self.place(address) {
                    places.insert(place, i);
                }
            }
            if let Ok(place) = self.place(&w.address) {
                main.insert(i, place);
            }
        }
        let owners: HashMap<usize, usize> = self.owner.iter().map(|(i, a)| (*a, *i)).collect();
        for a in 0..self.accounts.len() {
            let account = &self.accounts[a];
            if account.kind != "User" {
                continue;
            }
            let owner = owners.get(&a).copied();
            if owner.is_some_and(|i| self.wanted[i].access == Access::Leave) {
                continue;
            }
            let others = |place: &(String, String)| {
                let i = places.get(place).copied();
                i.is_some() && i != owner
            };
            let has: BTreeSet<_> = (account.aliases.values())
                .map(|a| (a.name.clone(), a.domain_id.clone()))
                .collect();
            let keeps: BTreeSet<_> = has.iter().filter(|p| !others(p)).cloned().collect();
            let mut fields = Fields {
                aliases: (keeps != has).then_some(keeps),
                ..Fields::default()
            };
            // Renamed by hand to somebody else's address: out of the way, to its own name later.
            let place = (account.name.clone(), account.domain_id.clone());
            if let Some(i) = owner
                && main.get(&i) != Some(&place)
                && others(&place)
            {
                let aside = (self.wanted[i].id.clone(), self.domain_id(INTERNAL_DOMAIN)?);
                fields.name = Some(aside);
            }
            match self.set(a, fields).await {
                // Whoever needs the address is refused it, and that is reported.
                Ok(()) | Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn bring_in_line(&mut self, i: usize) -> Result<String, Error> {
        let w = &self.wanted[i];
        let name = self.place(&w.address)?;
        let aliases = w.aliases.iter().map(|a| self.place(a));
        let aliases = aliases.collect::<Result<BTreeSet<_>, _>>()?;
        let permissions = Permissions::without(closed(w.access));
        let quota = vm_quota(w.quota_bytes);
        let Some(a) = self.owner.get(&i).copied() else {
            let fields = Fields {
                name: Some(name),
                description: Some(tag(&w.id)),
                aliases: Some(aliases),
                permissions: Some(permissions),
                quota: Some(quota),
                plain_role: false,
            };
            let id = self.client.create(Op::AddAccount(&fields)).await?;
            self.report.changes += 1;
            if w.account_id.is_some() {
                self.report.remade.push(w.id.clone());
            }
            return Ok(id);
        };
        let is = &self.accounts[a];
        let has: BTreeSet<_> = (is.aliases.values())
            .map(|a| (a.name.clone(), a.domain_id.clone()))
            .collect();
        let same_aliases = has == aliases
            && is.aliases.len() == aliases.len()
            && is.aliases.values().all(|a| a.enable);
        let same_quota = is.quotas.len() == 1 && is.quotas.get("maxDiskQuota") == Some(&quota);
        let plain = is.roles.as_ref().is_some_and(|r| r.kind == "User") && !is.in_groups;
        let fields = Fields {
            name: ((&is.name, &is.domain_id) != (&name.0, &name.1)).then_some(name),
            description: (is.description != Some(tag(&w.id))).then(|| tag(&w.id)),
            aliases: (!same_aliases).then_some(aliases),
            permissions: (is.permissions.as_ref() != Some(&permissions)).then_some(permissions),
            quota: (!same_quota).then_some(quota),
            plain_role: !plain,
        };
        let id = is.id.clone();
        self.set(a, fields).await?;
        Ok(id)
    }

    async fn drop_domains(&mut self) -> Result<(), Error> {
        let mut used = self.domains_needed();
        used.insert(INTERNAL_DOMAIN.into());
        let names = self.domain_names();
        for account in &self.accounts {
            let aliases = account.aliases.values().map(|a| &a.domain_id);
            for id in aliases.chain([&account.domain_id]) {
                if let Some(name) = names.get(id.as_str()).filter(|n| !used.contains(**n)) {
                    used.insert(name.to_string());
                }
            }
        }
        for domain in self.domains.iter().filter(|d| !used.contains(&d.name)) {
            match self
                .client
                .change(Op::RemoveDomain(&domain.id), &domain.id)
                .await
            {
                Ok(()) => self.report.changes += 1,
                // Something there we don't look at. It does no harm.
                Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn measure(&mut self) -> Result<(), Error> {
        let mut queued: HashMap<String, u64> = HashMap::new();
        for letter in self.client.queued().await? {
            for address in letter.recipients.keys() {
                let address = address.to_ascii_lowercase();
                let plain = match address.rsplit_once('@') {
                    Some((local, domain)) => {
                        let local = local.split('+').next().unwrap_or(local);
                        format!("{local}@{domain}")
                    }
                    None => continue,
                };
                let sum = queued.entry(plain).or_default();
                *sum = sum.saturating_add(letter.size);
            }
        }
        for (i, a) in &self.owner {
            let w = &self.wanted[*i];
            let addresses = std::iter::once(&w.address).chain(&w.aliases);
            let waiting = addresses.filter_map(|a| queued.get(a));
            self.report.usage.push(Usage {
                id: w.id.clone(),
                used_bytes: self.accounts[*a].used_disk_quota,
                queued_bytes: waiting.fold(0, |sum, n| sum.saturating_add(*n)),
            });
        }
        Ok(())
    }
}
