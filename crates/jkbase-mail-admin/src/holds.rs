//! What a mail server holds, asked before its upgrade and of the new version
//! (docs/managed-mailboxes-design.md §3.6): the new one must know every account and all their mail.
//!
//! Both answers are a guest's. All a false one can do is to end its own upgrade, or to have it go
//! on with a disk that is its own to spoil.

use crate::client::{Client, Dial, Error};
use crate::ops::Account;
use jkbase_common::mailbox::INTERNAL_DOMAIN;
use std::collections::BTreeMap;

/// What may have come in after the first question: a letter that was on its way when the gate closed.
const ON_ITS_WAY: u64 = 64 << 20;

/// By the VM's ids, which an upgrade keeps.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Holds {
    domains: BTreeMap<String, String>,
    accounts: BTreeMap<String, Known>,
    /// In the VM's own queue.
    queued: u64,
}

/// An account, as far as the host set it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    is: (String, String, String, String),
    /// In bytes. `None` for the host's own accounts: a probe's letter comes and goes.
    used: Option<u64>,
}

pub async fn holds<D: Dial>(client: &Client<D>) -> Result<Holds, Error> {
    // The queue first: a letter that leaves it meanwhile is counted twice, and never not at all.
    let queued = client.queued().await?;
    let queued = queued
        .iter()
        .fold(0u64, |sum, l| sum.saturating_add(l.size));
    let domains = client.domains().await?.into_iter();
    let domains: BTreeMap<_, _> = domains.map(|d| (d.id, d.name)).collect();
    let known = |a: Account| {
        let hosts = domains.get(&a.domain_id).map(String::as_str) == Some(INTERNAL_DOMAIN);
        let known = Known {
            is: (
                a.kind,
                a.name,
                a.domain_id,
                a.description.unwrap_or_default(),
            ),
            used: (!hosts).then_some(a.used_disk_quota),
        };
        (a.id, known)
    };
    let accounts = client.accounts().await?.into_iter().map(known).collect();
    Ok(Holds {
        domains,
        accounts,
        queued,
    })
}

impl Holds {
    /// Why `now`, which the new version says, isn't what was there before. In the host's own words.
    pub fn differs(&self, now: &Self) -> Option<String> {
        if self.domains != now.domains {
            let (was, is) = (self.domains.len(), now.domains.len());
            return Some(format!("other domains: {was} before, {is} now"));
        }
        if !self.accounts.keys().eq(now.accounts.keys()) {
            let (was, is) = (self.accounts.len(), now.accounts.len());
            return Some(format!("other accounts: {was} before, {is} now"));
        }
        let more = self.queued.saturating_mul(2).saturating_add(ON_ITS_WAY);
        for (was, is) in self.accounts.values().zip(now.accounts.values()) {
            if was.is != is.is {
                return Some("an account isn't the mailbox's it was".into());
            }
            let (Some(was), Some(is)) = (was.used, is.used) else {
                continue;
            };
            if !(was..=was.saturating_add(more)).contains(&is) {
                return Some(format!("an account held {was} bytes, and holds {is} now"));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What waits in the queue may be delivered by the new version.
    #[test]
    fn a_letter_from_the_queue_may_have_arrived() {
        let one = |used, queued| Holds {
            accounts: [(
                "a".to_string(),
                Known {
                    is: Default::default(),
                    used: Some(used),
                },
            )]
            .into(),
            queued,
            ..Holds::default()
        };
        let much = ON_ITS_WAY + 10;
        assert!(one(0, 0).differs(&one(much, 0)).is_some());
        assert_eq!(one(0, 10).differs(&one(much, 0)), None);
        assert_eq!(one(0, u64::MAX).differs(&one(u64::MAX, 0)), None);
    }
}
