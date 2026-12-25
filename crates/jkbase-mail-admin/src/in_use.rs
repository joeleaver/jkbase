//! How much one mailbox holds, asked just before a letter is given to it: the mail program says
//! `250` to a letter for a full mailbox and keeps it in its own queue, so whether there is room is
//! the host's to decide (docs/managed-mailboxes-design.md §5.4).

use crate::client::{Client, Dial, Error};
use crate::ops::{Account, Kind, Queued};
use std::collections::HashMap;

/// The bytes of the letters in the VM's own queue, by recipient without its `+` part.
pub(crate) struct Waiting(HashMap<String, u64>);

impl Waiting {
    pub(crate) fn new(queue: Vec<Queued>) -> Self {
        let mut by: HashMap<String, u64> = HashMap::new();
        for letter in queue {
            for address in letter.recipients.keys() {
                let address = address.to_ascii_lowercase();
                let Some((local, domain)) = address.rsplit_once('@') else {
                    continue;
                };
                let local = local.split('+').next().unwrap_or(local);
                let sum = by.entry(format!("{local}@{domain}")).or_default();
                *sum = sum.saturating_add(letter.size);
            }
        }
        Self(by)
    }

    /// For a mailbox with these addresses.
    pub(crate) fn bytes<'a>(&self, addresses: impl Iterator<Item = &'a String>) -> u64 {
        let of = addresses.filter_map(|a| self.0.get(a));
        of.fold(0, |sum, n| sum.saturating_add(*n))
    }
}

/// What the VM says of one mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InUse {
    Bytes {
        used: u64,
        queued: u64,
    },
    /// Its account takes no mail: closed when the mailbox was deleted, and not opened again yet.
    Closed,
    /// No account at its main address is this mailbox's.
    Missing,
}

/// Ask what the mailbox `id`, whose account was `account`, holds now. `address` is its main one: a
/// letter goes by that, so it must lead to this account and no other.
pub async fn in_use<D: Dial>(
    client: &Client<D>,
    id: &str,
    account: &str,
    address: &str,
    aliases: &[String],
) -> Result<InUse, Error> {
    // The queue first: a letter that leaves it meanwhile is counted twice, and never not at all.
    let waiting = Waiting::new(client.queued().await?);
    let Some(is) = client.account(account).await?.filter(|a| a.belongs_to(id)) else {
        return Ok(InUse::Missing);
    };
    let domains = client.domains_by_id(&is.domain_id).await?;
    let at = |domain: &str| format!("{}@{domain}", is.name) == address;
    if !domains.iter().any(|d| at(&d.name)) {
        return Ok(InUse::Missing);
    }
    if !is.takes_mail() {
        return Ok(InUse::Closed);
    }
    let address = address.to_string();
    Ok(InUse::Bytes {
        used: is.used_disk_quota,
        queued: waiting.bytes(std::iter::once(&address).chain(aliases)),
    })
}

impl Account {
    fn takes_mail(&self) -> bool {
        let off = |p: &crate::ops::Permissions| p.disabled.get("emailReceive") == Some(&true);
        !self.permissions.as_ref().is_some_and(off)
    }
}

impl<D: Dial> Client<D> {
    async fn domains_by_id(&self, id: &str) -> Result<Vec<crate::ops::Domain>, Error> {
        if !crate::ops::sound(id) {
            return Err(crate::client::broken("a domain's id that is none"));
        }
        self.get(Kind::Domain, &[id.to_string()]).await
    }
}
