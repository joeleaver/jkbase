//! Managed mail (M1): the reconciler's side of mail domains — the publishable set it and the
//! provisioner build from, and the sweeps each pass runs (unbound and expired rows, retired keys).
//!
//! **One bad row is never everyone's outage.** A row this binary can't decode is logged, skipped
//! and counted ([`PublishableSet::unreadable`]), never garbage-collected; the reconciler and the
//! provisioner then hold every removal for the pass, since the records or identity of a row they
//! can't read look exactly like ones nobody wants.

use super::mail_domains::{Binding, binding_in, decode, unreadable_row};
use super::*;

/// A verified, still-bound mail domain and its DKIM state: one entry of the publishable set.
pub struct PublishableMailDomain {
    pub domain: MailDomain,
    pub dkim: Option<DkimState>,
    /// The platform's own: published like the others, sent from by people only.
    pub platform: bool,
}

/// [`Store::list_publishable_mail_domains`]: the set, and how many rows were skipped unread.
pub struct PublishableSet {
    pub domains: Vec<PublishableMailDomain>,
    /// Rows that couldn't be read (a mail domain, its binding or its keys). Non-zero = some of
    /// what belongs in DNS and at the provider is unknown this pass: remove nothing.
    pub unreadable: usize,
}

impl Store {
    /// Drop retiring keys whose grace week is over (their records then leave DNS). Returns how many.
    pub fn retire_expired_dkim(&self, now: u64) -> Result<usize> {
        let txn = self.db.begin_write()?;
        let mut n = 0;
        {
            let mut keys = txn.open_table(MAIL_DKIM_KEYS)?;
            let mut due = Vec::new();
            for entry in keys.iter()? {
                let (k, v) = entry?;
                let mut s: DkimState = match decode(v.value()) {
                    Ok(s) => s,
                    Err(e) => {
                        unreadable_row("dkim state", k.value(), &e);
                        continue;
                    }
                };
                if s.retiring.as_ref().is_some_and(|r| now >= r.retire_at) {
                    s.retiring = None;
                    due.push((k.value().to_string(), s));
                }
            }
            for (k, s) in due {
                keys.insert(k.as_str(), serde_json::to_vec(&s)?.as_slice())?;
                n += 1;
            }
        }
        txn.commit()?;
        Ok(n)
    }

    /// Garbage-collect mail domains whose binding no longer holds (custom domain removed, taken
    /// over, project deleted or re-owned), and pending ones never verified within
    /// [`Self::PENDING_MAIL_DOMAIN_TTL_SECS`] (they have no key and no record of ours, so the row
    /// is all there is). Each is re-checked under the write lock before it goes.
    pub fn gc_mail_domains(&self, now: u64) -> Result<Vec<MailDomain>> {
        let txn = self.db.begin_write()?;
        let mut dropped = Vec::new();
        {
            let all: Vec<MailDomain> = {
                let mail = txn.open_table(MAIL_DOMAINS)?;
                let mut v = Vec::new();
                for entry in mail.iter()? {
                    let (k, val) = entry?;
                    match decode(val.value()) {
                        Ok(md) => v.push(md),
                        Err(e) => unreadable_row("mail domain", k.value(), &e),
                    }
                }
                v
            };
            for md in all {
                // Of a [`Binding::Bound`] one only: the platform's own domain waits for its records
                // as long as they take, and only an operator takes it back.
                let expired = md.status == MailDomainStatus::Pending
                    && now
                        >= md
                            .created_unix
                            .saturating_add(Self::PENDING_MAIL_DOMAIN_TTL_SECS);
                let binding =
                    match binding_in(&txn.open_table(DOMAINS)?, &txn.open_table(PROJECTS)?, &md) {
                        Ok(b) => b,
                        Err(e) => {
                            unreadable_row("mail domain binding", &md.domain, &e);
                            continue;
                        }
                    };
                if binding == Binding::Unbound || (expired && binding == Binding::Bound) {
                    Self::drop_mail_domain_in(&txn, &md)?;
                    dropped.push(md);
                }
            }
        }
        txn.commit()?;
        Ok(dropped)
    }

    /// Every mail domain whose records belong in DNS now: Verified, still bound, and its project
    /// approved for outbound in effect (D11 and MB2: nothing is published for a project an admin
    /// hasn't approved for both, so a mail revoke unpublishes at once),
    /// with its DKIM state, read in one snapshot. The DNS reconciler's and the provisioner's
    /// desired sets are built from exactly this.
    pub fn list_publishable_mail_domains(&self) -> Result<PublishableSet> {
        let txn = self.db.begin_read()?;
        let mail = txn.open_table(MAIL_DOMAINS)?;
        let domains = txn.open_table(DOMAINS)?;
        let projects = txn.open_table(PROJECTS)?;
        let keys = txn.open_table(MAIL_DKIM_KEYS)?;
        let outbound = txn.open_table(MAIL_OUTBOUND)?;
        let approvals = txn.open_table(MAIL_APPROVALS)?;
        let mut out = PublishableSet {
            domains: Vec::new(),
            unreadable: 0,
        };
        for entry in mail.iter()? {
            let (k, v) = entry?;
            let md: MailDomain = match decode(v.value()) {
                Ok(md) => md,
                Err(e) => {
                    unreadable_row("mail domain", k.value(), &e);
                    out.unreadable += 1;
                    continue;
                }
            };
            if md.status != MailDomainStatus::Verified {
                continue;
            }
            let platform = match binding_in(&domains, &projects, &md) {
                Ok(Binding::Bound) => false,
                Ok(Binding::Platform) => true,
                Ok(Binding::Unbound | Binding::Indeterminate) => continue,
                Err(e) => {
                    unreadable_row("mail domain binding", &md.domain, &e);
                    out.unreadable += 1;
                    continue;
                }
            };
            let approved = Self::outbound_bound_in(&outbound, &projects, &approvals, &md.project_id)?
                .is_some_and(|o| o.approved() && o.tenant_id == md.tenant_id);
            if !approved {
                continue;
            }
            let dkim = match keys.get(md.dom_id.as_str())? {
                Some(v) => match decode(v.value()) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        unreadable_row("dkim state", &md.dom_id, &e);
                        out.unreadable += 1;
                        continue;
                    }
                },
                None => None,
            };
            out.domains.push(PublishableMailDomain {
                domain: md,
                dkim,
                platform,
            });
        }
        Ok(out)
    }
}
