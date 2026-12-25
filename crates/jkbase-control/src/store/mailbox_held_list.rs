//! Managed mailboxes: the mail that waits, as a project's owner sees and settles it
//! (docs/managed-mailboxes-design.md §5.4). By the project and its present plane, never by an id
//! alone: another project's letter is as good as none.

use super::mail_inbound::valid_in_id;
use super::mail_sends::decode;
use super::mailbox_age::{DELETED_AFTER_SECS, HELD_TOLD_AFTER_SECS};
use super::mailbox_held::{put_copy, settled_key, valid_target, waiting_key};
use super::mailbox_log::MAIL_DELETED;
use super::mailbox_plane::{entry, under};
use super::*;
use jkbase_common::mail_inbound::MailboxTarget;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Rows one page looks at: what it doesn't show counts too.
const LOOKED_AT: usize = 5000;

/// A letter that waits. Of its content nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldLetter {
    /// `{mailbox id}.{in_id}`: one letter for one mailbox.
    pub id: String,
    /// The mailbox's address; empty if its row can't be read.
    pub mailbox: String,
    /// As the sender wrote them.
    pub from: String,
    pub to: Vec<String>,
    pub size: u64,
    pub received_unix: u64,
    /// Not tried any more until somebody asks for it.
    pub set_aside: bool,
    /// Of the last try; `None` if there was none.
    pub why: Option<HeldWhy>,
    pub tried_unix: Option<u64>,
    /// When it is set aside and its owner was told: how much longer it is kept, at least.
    pub deleted_in_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HeldPage {
    pub letters: Vec<HeldLetter>,
    /// Where the next page begins (`after`); `None` at the end. There may be one behind a page
    /// with nothing on it.
    pub next: Option<String>,
}

/// What the owner wants done with letters that wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldAction {
    DeliverAgain,
    Delete,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HeldDone {
    pub done: usize,
    /// Those that don't wait any more, or never did.
    pub not_found: Vec<String>,
}

/// The letter `id` of a plane.
fn letter(mbx_id: &str, id: &str) -> Option<(MailboxTarget, String)> {
    let (mailbox_id, in_id) = id.split_once('.')?;
    let t = MailboxTarget {
        mbx_id: mbx_id.into(),
        mailbox_id: mailbox_id.into(),
    };
    (valid_target(&t) && valid_in_id(in_id)).then(|| (t, in_id.into()))
}

impl Store {
    /// The most letters on a page, and in one [`Store::settle_held_mail`].
    pub const HELD_AT_ONCE: usize = 200;

    /// The letters that wait for the project's mailboxes, or for the one with `address`: those a
    /// try has failed for, or older than an hour. `None`: no mailboxes, or no such one.
    pub fn held_mail(
        &self,
        project_id: &str,
        address: Option<&str>,
        after: Option<&str>,
        limit: usize,
        now: u64,
    ) -> Result<Option<HeldPage>> {
        let txn = self.db.begin_read()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(None);
        };
        let mbx = &plane.mbx_id;
        let counted = Self::mailbox_time_in(&txn)?;
        let mut names = HashMap::new();
        let mut only = None;
        let (lo, hi) = under(mbx);
        for e in txn.open_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
            let Ok(m) = decode::<Mailbox>(e?.1.value()) else {
                continue; // told of wherever its mail is
            };
            if address.is_some_and(|a| m.address == a || m.aliases.iter().any(|x| x == a)) {
                only = Some(m.id.clone());
            }
            names.insert(m.id, m.address);
        }
        if address.is_some() && only.is_none() {
            return Ok(None);
        }
        let (mut at, end) = match &only {
            Some(id) => under(&format!("{mbx}|{id}|w")),
            None => under(mbx),
        };
        if let Some((t, in_id)) = after.and_then(|a| letter(mbx, a)) {
            // The key right behind it, and never one before the range.
            at = at.max(format!("{}\0", waiting_key(&t, &in_id)));
        }
        let rows = txn.open_table(MAIL_INBOUND)?;
        let mut page = HeldPage::default();
        let mut looked = 0;
        'mailboxes: while at < end {
            let Some(first) = rows.range(at.as_str()..end.as_str())?.next() else {
                break;
            };
            let key = first?.0.value().to_string();
            let Some(mailbox_id) = key.split('|').nth(1) else {
                break;
            };
            let (lo, hi) = under(&format!("{mbx}|{mailbox_id}|w"));
            if at < hi {
                for e in rows.range(at.as_str().max(lo.as_str())..hi.as_str())? {
                    let (k, v) = e?;
                    let id = format!("{mailbox_id}.{}", &k.value()[lo.len()..]);
                    if page.letters.len() == limit || looked == LOOKED_AT {
                        break 'mailboxes;
                    }
                    looked += 1;
                    page.next = Some(id.clone());
                    let Ok(c) = decode::<MailboxCopy>(v.value()) else {
                        continue;
                    };
                    let name = names.get(mailbox_id).cloned().unwrap_or_default();
                    page.letters.extend(shown(id, name, c, counted, now));
                }
            }
            at = under(&format!("{mbx}|{mailbox_id}")).1;
            if at >= end || rows.range(at.as_str()..end.as_str())?.next().is_none() {
                page.next = None;
            }
        }
        if looked == 0 {
            page.next = None;
        }
        Ok(Some(page))
    }

    /// Have letters tried again, or delete them, set aside or not: what `who` asked for is in the
    /// change log. The edge asks about each again within hours, and hears it then. `None`: the project
    /// has no mailboxes.
    pub fn settle_held_mail(
        &self,
        project_id: &str,
        ids: &[String],
        action: HeldAction,
        who: &str,
        now: u64,
    ) -> Result<Option<HeldDone>> {
        let txn = self.db.begin_write()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(None);
        };
        let mut out = HeldDone::default();
        let mut told: BTreeMap<String, (u64, String)> = BTreeMap::new();
        {
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            for id in ids.iter().collect::<BTreeSet<_>>() {
                let copy = match letter(&plane.mbx_id, id) {
                    Some((t, in_id)) => {
                        let row = rows.get(waiting_key(&t, &in_id).as_str())?;
                        let copy = row.map(|v| decode::<MailboxCopy>(v.value())).transpose()?;
                        copy.map(|c| (t, in_id, c))
                    }
                    None => None,
                };
                use MailboxCopyState::{Deleted, SetAside, Waiting};
                let Some((t, in_id, mut c)) =
                    copy.filter(|(_, _, c)| matches!(c.state, Waiting { .. } | SetAside { .. }))
                else {
                    out.not_found.push(id.to_string());
                    continue;
                };
                c.count = None;
                let key = waiting_key(&t, &in_id);
                match action {
                    HeldAction::DeliverAgain => {
                        c.state = Waiting { held: None };
                        put_copy(&mut rows, &key, &c)?;
                    }
                    HeldAction::Delete => {
                        c.state = Deleted {
                            at: now,
                            who: who.into(),
                        };
                        rows.remove(key.as_str())?;
                        put_copy(&mut rows, &settled_key(&t, &in_id), &c)?;
                    }
                }
                out.done += 1;
                let of = told.entry(t.mailbox_id).or_default();
                *of = (of.0 + 1, in_id);
            }
        }
        for (mailbox_id, (n, last)) in told {
            let mut e = entry(
                now,
                who,
                match action {
                    HeldAction::DeliverAgain => "mail_retry",
                    HeldAction::Delete => MAIL_DELETED,
                },
            );
            let row = Self::find_mailbox_in(&txn, &plane.mbx_id, |m| m.id == mailbox_id)?.0;
            e.address = row.map(|m| m.address).unwrap_or_default();
            e.detail = last;
            e.count = n;
            Self::log_mailbox_change_in(&txn, &plane.mbx_id, e)?;
        }
        txn.commit()?;
        Ok(Some(out))
    }
}

fn shown(
    id: String,
    mailbox: String,
    c: MailboxCopy,
    counted: u64,
    now: u64,
) -> Option<HeldLetter> {
    let (set_aside, held) = match c.state {
        MailboxCopyState::Waiting { held } => (false, held),
        MailboxCopyState::SetAside { held, .. } => (true, held),
        _ => return None,
    };
    let waited = c.count.map_or(0, |c| counted.saturating_sub(c.from));
    let old = waited >= HELD_TOLD_AFTER_SECS
        || now.saturating_sub(c.created_unix) >= HELD_TOLD_AFTER_SECS;
    if !set_aside && held.is_none() && !old {
        return None;
    }
    let told = c.count.and_then(|c| c.told).filter(|_| set_aside);
    Some(HeldLetter {
        id,
        mailbox,
        from: c.envelope_from,
        to: c.recipients,
        size: c.size,
        received_unix: c.created_unix,
        set_aside,
        why: held.as_ref().map(|h| h.why),
        tried_unix: held.map(|h| h.since),
        deleted_in_secs: told.map(|t| DELETED_AFTER_SECS.saturating_sub(counted.saturating_sub(t))),
    })
}
