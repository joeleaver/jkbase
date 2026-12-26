//! The mailbox the host's own probes go to (docs/managed-mailboxes-design.md §5.4): emptied after
//! each, and made anew when the VM refuses one.
//!
//! [`clear_probe`] and [`remake_probe`] destroy mail without a mailbox's deletion being over (the rule in
//! [`crate::mark`]), so they work on one account only, looked up anew each time and held against all
//! that tells it from a customer's.

use crate::client::{Client, Dial, Error, broken};
use crate::ops::{Account, Domain, Fields, Kind, MAX_LISTED, Op, sound};
use jkbase_common::mailbox::{INTERNAL_DOMAIN, PROBE_ACCOUNT};
use serde_json::Value;
use std::collections::BTreeSet;

/// Letters destroyed at once, and how often in one go: more than three days of probes, one every
/// five minutes, none of which was deleted. The rest is for the next time.
const LETTERS: usize = 200;
const ROUNDS: usize = 5;
/// Objects with one name. There is one, or none.
const NAMESAKES: usize = 10;
/// As the agent's first boot gives it.
const QUOTA: u64 = 64 << 20;

/// Destroy every letter in the probe's mailbox, those an earlier run left behind too, and none in any
/// other. `Ok` once the VM says it is empty: a letter still in its queue then comes later, and
/// goes with the next one's.
pub async fn clear_probe<D: Dial>(client: &Client<D>) -> Result<(), Error> {
    let (_, account) = find(client).await?;
    let account = account.ok_or_else(|| Error::Refused("the probe has no account".into()))?;
    let (mut seen, mut listed) = (BTreeSet::new(), 0);
    for round in 0..=ROUNDS {
        let (answer, size) = client.sized(Op::ProbeLetters(&account.id, LETTERS)).await?;
        listed += size;
        if listed > MAX_LISTED {
            return Err(broken("too much of the probe's letters"));
        }
        let letters = ids(&answer, LETTERS)?;
        if letters.is_empty() {
            return Ok(());
        }
        if round == ROUNDS {
            break;
        }
        if !letters.iter().all(|id| seen.insert(id.clone())) {
            return Err(broken("a letter destroyed, but still there"));
        }
        let op = Op::RemoveProbeLetters(&account.id, &letters);
        let answer = client.call(op).await?;
        let gone = answer["destroyed"].as_array();
        let gone: BTreeSet<&str> = gone
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !letters.iter().all(|id| gone.contains(id.as_str())) {
            return Err(broken("not said to be done"));
        }
    }
    Err(broken("the probe's mailbox still holds letters"))
}

/// Whether the letter with this `Message-ID`, given without its brackets, is in the probe's mailbox
/// and can be read. To be asked of a mailbox that [`clear_probe`] emptied: of many letters only
/// some are looked at.
pub async fn probe_arrived<D: Dial>(client: &Client<D>, message_id: &str) -> Result<bool, Error> {
    let (_, account) = find(client).await?;
    let account = account.ok_or_else(|| Error::Refused("the probe has no account".into()))?;
    let letters = client.call(Op::ProbeLetters(&account.id, LETTERS)).await?;
    let letters = ids(&letters, LETTERS)?;
    if letters.is_empty() {
        return Ok(false);
    }
    let op = Op::ProbeLetterNames(&account.id, &letters);
    let answer = client.call(op).await?;
    let list = answer["list"].as_array().ok_or_else(|| broken("no list"))?;
    let names = list.iter().filter_map(|l| l["messageId"].as_array());
    Ok(names.flatten().any(|name| name == message_id))
}

/// Make the probe's account anew, whatever became of the old one: it takes letters as every mailbox
/// does, and nobody signs in to it. A run cut short is made good by the next.
pub async fn remake_probe<D: Dial>(client: &Client<D>) -> Result<(), Error> {
    let (domain, old) = find(client).await?;
    if let Some(old) = old {
        client.change(Op::RemoveAccount(&old.id), &old.id).await?;
        if client.account(&old.id).await?.is_some() {
            return Err(Error::Refused("destroyed, but still there".into()));
        }
    }
    let new = Fields {
        name: Some((PROBE_ACCOUNT.into(), domain)),
        quota: Some(QUOTA),
        // The role the settings name for it is the one every account has by default.
        plain_role: true,
        ..Fields::default()
    };
    client.create(Op::AddAccount(&new)).await.map(drop)
}

/// The id of the internal domain, and the probe's account in it. One by that name which isn't as
/// the host makes it is an error: it might hold somebody's mail.
async fn find<D: Dial>(client: &Client<D>) -> Result<(String, Option<Account>), Error> {
    let domains = ids(&client.call(Op::InternalDomain).await?, NAMESAKES)?;
    let mut domains: Vec<Domain> = client.get(Kind::Domain, &domains).await?;
    domains.retain(|d| d.name == INTERNAL_DOMAIN);
    let (Some(domain), true) = (domains.pop(), domains.is_empty()) else {
        return Err(broken("not one internal domain"));
    };
    let accounts = ids(
        &client.call(Op::ProbeAccounts(&domain.id)).await?,
        NAMESAKES,
    )?;
    let mut accounts: Vec<Account> = client.get(Kind::Account, &accounts).await?;
    accounts.retain(|a| a.name == PROBE_ACCOUNT && a.domain_id == domain.id);
    let account = accounts.pop();
    if !accounts.is_empty() {
        return Err(broken("more than one account of the probe's"));
    }
    if account.as_ref().is_some_and(|a| !a.is_nobodys()) {
        let why = "the probe's account isn't as the host makes it".to_string();
        return Err(Error::Refused(why));
    }
    Ok((domain.id, account))
}

impl Account {
    /// No mailbox's account, and nobody else's mail comes to it. Its role and permissions don't
    /// matter: those may be what is broken.
    fn is_nobodys(&self) -> bool {
        self.kind == "User"
            && self.aliases.is_empty()
            && !self.in_groups
            && self.description.as_deref().unwrap_or_default().is_empty()
    }
}

/// The ids in the answer to a query for `most`.
fn ids(answer: &Value, most: usize) -> Result<Vec<String>, Error> {
    let ids = answer["ids"].as_array().ok_or_else(|| broken("no ids"))?;
    if ids.len() > most {
        return Err(broken("more ids than asked for"));
    }
    let ids = ids.iter().map(|id| id.as_str().filter(|id| sound(id)));
    let ids: Option<Vec<_>> = ids.map(|id| id.map(str::to_string)).collect();
    ids.ok_or_else(|| broken("an id that is none"))
}
