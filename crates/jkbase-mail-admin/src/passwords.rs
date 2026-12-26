//! App passwords (docs/managed-mailboxes-design.md §4.4). **The host knows one by its tag,** random
//! and never used twice, which it writes into the description: the VM's number for it is given out
//! again. The secret is the VM's, and passes through here once, on its way to whoever asked.

use crate::client::{Client, Dial, Error, broken, taken};
use crate::ops::{Op, Password, sound};
use crate::reconcile::{Access, Run};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

/// How long the password of an export lets in, whatever becomes of the export.
pub const EXPORT_LIFE: Duration = Duration::from_secs(60 * 60);

/// More than any account has: the host allows a mailbox 20.
const MAX_PASSWORDS: usize = 200;

/// The secret of a new app password: in no `Debug`, and so in no log.
pub struct NewPassword(String);

impl NewPassword {
    #[cfg(test)]
    pub(crate) fn for_test(secret: &str) -> Self {
        Self(secret.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for NewPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("NewPassword(..)")
    }
}

impl<D: Dial> Client<D> {
    async fn passwords(&self, account: &str) -> Result<Vec<Password>, Error> {
        let mut answer = self.call(Op::Passwords(account)).await?;
        let Value::Array(list) = taken(&mut answer, "/list") else {
            return Err(broken("no list"));
        };
        if list.len() > MAX_PASSWORDS {
            return Err(broken("too many app passwords"));
        }
        let mut ids = BTreeSet::new();
        let mut out = Vec::new();
        for object in list {
            // The error could quote what it didn't like.
            let password: Password = serde_json::from_value(object)
                .map_err(|_| broken("app password not as expected"))?;
            if !sound(&password.id) || !ids.insert(password.id.clone()) {
                return Err(broken("an app password's id that is none"));
            }
            out.push(password);
        }
        Ok(out)
    }

    /// Destroy those of `account` that `gone` picks, and look that they are. `true` if any was there.
    async fn drop_passwords(
        &self,
        account: &str,
        listed: Vec<Password>,
        gone: impl Fn(&Password) -> bool,
    ) -> Result<bool, Error> {
        let mut any = false;
        for password in listed.iter().filter(|p| gone(p)) {
            any = true;
            let op = Op::RemovePassword(account, &password.id);
            match self.change(op, &password.id).await {
                // The look below tells.
                Ok(()) | Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if any && self.passwords(account).await?.iter().any(gone) {
            return Err(Error::Refused("an app password stays".into()));
        }
        Ok(any)
    }
}

/// A new app password with this tag for `mailbox`, whose account `account` is. Nothing else may
/// change this server's accounts meanwhile. **On any error it may be there all the same:**
/// [`remove_password`] then, or the next [`crate::reconcile()`], which knows no such tag.
pub async fn add_password<D: Dial>(
    client: &Client<D>,
    mailbox: &str,
    account: &str,
    tag: &str,
) -> Result<NewPassword, Error> {
    add(client, mailbox, account, Op::AddPassword(account, tag)).await
}

/// The same for an export: it can only read, only from the host's address, and ends by itself after
/// [`EXPORT_LIFE`]. The next [`crate::reconcile()`] that isn't told of its tag destroys it.
pub async fn add_export_password<D: Dial>(
    client: &Client<D>,
    mailbox: &str,
    account: &str,
    tag: &str,
) -> Result<NewPassword, Error> {
    let until = chrono::Utc::now() + EXPORT_LIFE;
    let op = Op::AddExportPassword(account, tag, until);
    add(client, mailbox, account, op).await
}

/// `op` makes an app password for `account`.
async fn add<D: Dial>(
    client: &Client<D>,
    mailbox: &str,
    account: &str,
    op: Op<'_>,
) -> Result<NewPassword, Error> {
    // With the host's table put back from an older copy, that id may be another's by now.
    let is = client.account(account).await?;
    if !is.is_some_and(|a| a.belongs_to(mailbox)) {
        return Err(Error::Refused("the account isn't this mailbox's".into()));
    }
    let mut answer = client.call(op).await?;
    match taken(&mut answer, "/created/new/secret") {
        Value::String(s)
            if (16..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(NewPassword(s))
        }
        _ => Err(broken("no password in the answer")),
    }
}

/// Destroy the app password with this tag, if it is there.
pub async fn remove_password<D: Dial>(
    client: &Client<D>,
    account: &str,
    tag: &str,
) -> Result<(), Error> {
    let listed = client.passwords(account).await?;
    let gone = |p: &Password| p.description == tag;
    client.drop_passwords(account, listed, gone).await?;
    Ok(())
}

impl<D: Dial> Run<'_, D> {
    /// Every account has the app passwords its mailbox lists, and no other: what was revoked goes,
    /// and what was made just before the host stopped, whose secret nobody was told.
    pub(crate) async fn passwords(&mut self) -> Result<(), Error> {
        for (i, w) in self.wanted.iter().enumerate() {
            if w.access == Access::Leave {
                continue;
            }
            let lose = |tag: &String| (w.id.clone(), tag.clone());
            let Some(a) = self.owner.get(&i).copied() else {
                self.report.lost.extend(w.passwords.iter().map(lose));
                self.report.shut.push(w.id.clone());
                continue;
            };
            match self.passwords_of(a, &w.passwords).await {
                Ok(there) => {
                    let lost = w.passwords.iter().filter(|t| !there.contains(*t));
                    self.report.lost.extend(lost.map(lose));
                    if w.access == Access::Open || self.is_out(a) {
                        self.report.shut.push(w.id.clone());
                    }
                }
                Err(Error::Refused(why)) => {
                    self.ajar.insert(i);
                    self.report.refused.push((w.id.clone(), why));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Leave account `a` only the app passwords with these tags. All tags it had.
    async fn passwords_of(&mut self, a: usize, tags: &[String]) -> Result<HashSet<String>, Error> {
        let account = self.accounts[a].id.clone();
        let listed = self.client.passwords(&account).await?;
        let there = listed.iter().map(|p| p.description.clone()).collect();
        let gone = |p: &Password| !tags.contains(&p.description);
        if self.client.drop_passwords(&account, listed, gone).await? {
            self.report.changes += 1;
        }
        Ok(there)
    }
}
