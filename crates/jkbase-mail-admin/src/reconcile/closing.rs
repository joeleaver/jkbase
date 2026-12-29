//! What someone may no longer do or have: sign-ins, deletions, accounts nobody knows, and the end of
//! a mailbox whose time is up. The rule for that end is in [`crate::mark`].

use super::{Access, Run, Wanted, closed};
use crate::client::{Dial, Error};
use crate::mark::{Mark, describe, read};
use crate::ops::{Fields, Op, Permissions};
use std::collections::{HashMap, HashSet};

impl<D: Dial> Run<'_, D> {
    /// Take from account `a` what `without` names, if it still has it.
    pub(super) async fn restrict(&mut self, a: usize, without: &[&str]) -> Result<(), Error> {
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

    /// Whether nobody can sign in to account `a`.
    pub(crate) fn is_out(&self, a: usize) -> bool {
        let own = self.accounts[a].permissions.as_ref();
        own.is_some_and(|p| {
            p.kind == "Merge"
                && p.enabled.is_empty()
                && p.disabled.get("authenticate") == Some(&true)
        })
    }

    /// Nobody signs in to account `a` any more. What else it can't do stays so: it may be closed as
    /// a deleted one is.
    async fn keep_out(&mut self, a: usize) -> Result<(), Error> {
        match self.is_out(a) {
            true => Ok(()),
            false => self.restrict(a, closed(Access::Suspended)).await,
        }
    }

    /// **A deletion that the account's mark doesn't allow is contested:** the table is older than the
    /// VM, put back from a copy, and the mailbox may have come back since. So it is with an account
    /// that has lost its description, for its mark went with it. Nobody signs in to it, as the table
    /// says; but its mark stays, and with it its mail.
    ///
    /// A deletion and its mark are one call: closed as deleted and unmarked is nothing we leave.
    pub(super) async fn close(&mut self) -> Result<(), Error> {
        for (i, w) in self.wanted.iter().enumerate() {
            let Some(a) = self.owner.get(&i).copied() else {
                continue;
            };
            let done = match w.access {
                Access::Open | Access::Leave => continue,
                Access::Suspended => self.restrict(a, closed(w.access)).await,
                Access::Deleted | Access::Purge => {
                    let mark = self.accounts[a].mark_for(&w.id);
                    if mark.is_some_and(|m| m.allows(w.deletion)) {
                        self.mark_deleted(a, w).await
                    } else {
                        self.contested.insert(i);
                        let why = "deleted, but its account knows better".to_string();
                        self.report.refused.push((w.id.clone(), why));
                        let done = self.keep_out(a).await;
                        if let Err(Error::Refused(why)) = &done {
                            self.report.refused.push((w.id.clone(), why.clone()));
                        }
                        done
                    }
                }
            };
            match done {
                // Said again, and reported, when it is brought in line or destroyed.
                Ok(()) | Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn mark_deleted(&mut self, a: usize, w: &Wanted) -> Result<(), Error> {
        let (is, should) = (&self.accounts[a], Permissions::without(closed(w.access)));
        let description = describe(&w.id, Mark::Deleted(w.deletion));
        let fields = Fields {
            permissions: (is.permissions.as_ref() != Some(&should)).then_some(should),
            description: (is.description.as_ref() != Some(&description)).then_some(description),
            ..Fields::default()
        };
        self.set(a, fields).await
    }

    /// Those that aren't deleted get their mark before anything else is done for them, and apart from
    /// it: whatever is refused or cut short later, a store from before the undelete is too late.
    pub(super) async fn mark_undone(&mut self) -> Result<(), Error> {
        for (i, w) in self.wanted.iter().enumerate() {
            let (Access::Open | Access::Suspended, Some(a)) =
                (w.access, self.owner.get(&i).copied())
            else {
                continue;
            };
            let is = &self.accounts[a];
            let description = is.description_when_live(w);
            let fields = Fields {
                description: (is.description.as_ref() != Some(&description)).then_some(description),
                ..Fields::default()
            };
            match self.set(a, fields).await {
                Ok(()) | Err(Error::Refused(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// **The one way to destroy a mailbox's mail.** Account `id` goes only if it says now, asked again, that it is
    /// `mailbox`'s and carries `deletion`, whose time the caller knows to be up. `Ok` when it is gone.
    async fn destroy(&mut self, id: &str, mailbox: &str, deletion: u64) -> Result<(), Error> {
        let Some(is) = self.client.account(id).await? else {
            return Ok(());
        };
        if is.mark_for(mailbox) != Some(Mark::Deleted(deletion)) {
            let why = "its account doesn't carry this deletion".to_string();
            return Err(Error::Refused(why));
        }
        self.client.change(Op::RemoveAccount(id), id).await?;
        if self.client.account(id).await?.is_some() {
            return Err(Error::Refused("destroyed, but still there".into()));
        }
        self.report.changes += 1;
        Ok(())
    }

    /// Accounts no mailbox is known for.
    pub(super) async fn strangers(
        &mut self,
        purged: impl Fn(&str) -> Option<u64>,
    ) -> Result<(), Error> {
        let known: HashSet<usize> = self.owner.values().copied().collect();
        let mut destroyed = HashSet::new();
        for a in (0..self.accounts.len()).filter(|a| !known.contains(a)) {
            let account = &self.accounts[a];
            if account.kind != "User" {
                self.report.strangers += 1;
                continue;
            }
            let id = account.id.clone();
            let named = account.description.as_deref().and_then(read);
            let named = named.filter(|(id, _)| !self.wanted.iter().any(|w| w.id == *id));
            // Purged, by the host's record, for the deletion it carries.
            let over = named.and_then(|(mailbox, mark)| {
                let n = purged(mailbox).filter(|n| mark == Mark::Deleted(*n))?;
                Some((mailbox.to_string(), n))
            });
            let mut done = Ok(());
            if let Some((mailbox, n)) = over {
                done = self.destroy(&id, &mailbox, n).await;
                if done.is_ok() {
                    destroyed.insert(id);
                    continue;
                }
            }
            // Its mail and its addresses stay, for whoever has to find out.
            if !matches!(done, Err(Error::Broken(_))) {
                done = self.keep_out(a).await;
            }
            self.report.strangers += 1;
            match done {
                Ok(()) => {}
                Err(Error::Refused(_)) => self.report.strangers_in += 1,
                Err(e) => return Err(e),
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

    pub(super) async fn purge(&mut self) -> Result<(), Error> {
        let mut destroyed = HashSet::new();
        for (i, w) in self.wanted.iter().enumerate() {
            if w.access != Access::Purge || self.contested.contains(&i) {
                continue;
            }
            if let Some(a) = self.owner.get(&i) {
                let id = self.accounts[*a].id.clone();
                match self.destroy(&id, &w.id, w.deletion).await {
                    Ok(()) => destroyed.insert(id),
                    Err(Error::Refused(why)) => {
                        self.report.refused.push((w.id.clone(), why));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
            }
            self.report.gone.push(w.id.clone());
        }
        self.forget(&destroyed);
        Ok(())
    }
}
