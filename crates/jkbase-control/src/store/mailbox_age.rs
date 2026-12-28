//! Managed mailboxes: how long accepted mail has waited, and what becomes of it
//! (docs/managed-mailboxes-design.md §5.4). After 14 days it is set aside, and 30 days after its
//! owner was told of *that* it is deleted, on record. Never without two notices: a letter is set
//! aside only once its owner was told that it is held, too, and that notice didn't come back within
//! 6 days. While no notice can be sent, all wait.
//!
//! **No clock that can be wrong decides it.** Time is counted: the seconds this server has run, by
//! the machine's monotonic clock, summed up in the store ([`Store::mailbox_time_passed`]). A date
//! that leaps adds nothing, and what passes while the server is down isn't counted: that only makes
//! mail wait longer. Every `u64` here called *counted* is a reading of that sum.
//!
//! The count of a letter stands still, and begins anew after, while its mailbox is deleted (it has
//! 30 days to come back), the project's mail is off (revoking deletes nothing), or its disk was put
//! back and isn't through ([`super::mailbox_restore`]).

use super::mail_domains::unreadable_row;
use super::mail_sends::decode;
use super::mailbox_held::{put_copy, settled_key, waiting_key};
use super::mailbox_log::MAIL_DELETED;
use super::mailbox_plane::{entry, under};
use super::*;
use jkbase_common::mail_inbound::MailboxTarget;
use std::collections::{BTreeMap, HashSet};

const DAY: u64 = 86_400;
/// Owners hear of mail that has waited this long.
pub const HELD_TOLD_AFTER_SECS: u64 = 3600;
pub const SET_ASIDE_AFTER_SECS: u64 = 14 * DAY;
/// How long the first notice must have stood before that: one that comes back does so sooner
/// (mail servers try for 5 days at most, as a rule), and
/// then the letter wasn't told of. Once it is set aside, only the second notice counts.
pub const TOLD_STANDS_SECS: u64 = 6 * DAY;
/// From when the owner was told that it is set aside.
pub const DELETED_AFTER_SECS: u64 = 30 * DAY;
/// The most one call of [`Store::mailbox_time_passed`] adds.
const PASSED_MOST_SECS: u64 = 3600;
/// The sum, in [`MAIL_GLOBAL`].
const COUNTED: &str = "mailbox_time_counted";
/// Copies changed in one transaction: it keeps out every other writer.
const AT_ONCE: usize = 500;

/// How long a copy has waited as it does now, by counted time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub from: u64,
    /// When its owner was told that it waits so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<u64>,
}

/// What [`Store::age_mailbox_copies`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Aged {
    pub set_aside: u64,
    pub deleted: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The time begins now.
    Begin,
    /// It doesn't run.
    Stop,
    SetAside,
    Delete,
}

fn step(c: &MailboxCopy, runs: bool, counted: u64) -> Option<Step> {
    let aside = match c.state {
        MailboxCopyState::Waiting { .. } => false,
        MailboxCopyState::SetAside { .. } => true,
        _ => return None,
    };
    let Some(count) = c.count else {
        return runs.then_some(Step::Begin);
    };
    if !runs {
        return Some(Step::Stop);
    }
    if count.from > counted {
        // The sum was lost: from another reading of it nothing can be told.
        return Some(Step::Begin);
    }
    let told = count.told?;
    if aside {
        (counted.saturating_sub(told) >= DELETED_AFTER_SECS).then_some(Step::Delete)
    } else {
        let stands = counted.saturating_sub(told) >= TOLD_STANDS_SECS;
        (stands && counted - count.from >= SET_ASIDE_AFTER_SECS).then_some(Step::SetAside)
    }
}

/// The mailboxes of a plane whose mail grows older. None, if the project's mail is off or its
/// restored disk isn't fit to serve yet.
struct Running(HashSet<String>);

impl Running {
    fn of(txn: &impl ReadTxn, mbx_id: &str) -> Result<Self> {
        let on = Store::plane_named_in(txn, mbx_id)?.is_some_and(|p| {
            use PlaneState::*;
            match p.state {
                // Shut by us, for as long as it takes: that mustn't use up a letter's time (§7).
                _ if p.in_restore() => false,
                Starting | On | Upgrading | Failed => true,
                Off | Revoked | Unknown => false,
            }
        });
        let mut ids = HashSet::new();
        if on {
            let (lo, hi) = under(mbx_id);
            for e in txn.read_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
                let (k, v) = e?;
                match decode::<Mailbox>(v.value()) {
                    Ok(m) if matches!(m.state, MailboxState::Deleted | MailboxState::Unknown) => {}
                    Ok(m) => {
                        ids.insert(m.id);
                    }
                    Err(e) => unreadable_row("mailbox", k.value(), &e),
                }
            }
        }
        Ok(Self(ids))
    }
}

impl Store {
    /// `secs` of the server's running time have passed since the last call.
    pub fn mailbox_time_passed(&self, secs: u64) -> Result<u64> {
        let txn = self.db.begin_write()?;
        let counted = Self::mailbox_time_in(&txn)?.saturating_add(secs.min(PASSED_MOST_SECS));
        txn.open_table(MAIL_GLOBAL)?
            .insert(COUNTED, serde_json::to_vec(&counted)?.as_slice())?;
        txn.commit()?;
        Ok(counted)
    }

    pub(super) fn mailbox_time_in(txn: &impl ReadTxn) -> Result<u64> {
        let t = txn.read_table(MAIL_GLOBAL)?;
        let row = t.get(COUNTED)?;
        row.map_or(Ok(0), |v| decode(v.value()))
    }

    /// Every accepted copy of the plane that isn't settled, with its mailbox's id.
    pub(super) fn each_unsettled(
        txn: &impl ReadTxn,
        mbx_id: &str,
        mut each: impl FnMut(MailboxCopy),
    ) -> Result<()> {
        let (lo, hi) = under(mbx_id);
        let rows = txn.read_table(MAIL_INBOUND)?;
        // Mailbox by mailbox, past the settled ones, which are many more.
        let mut at = lo;
        while let Some(first) = rows.range(at.as_str()..hi.as_str())?.next() {
            let key = first?.0.value().to_string();
            let Some(mailbox) = key.split('|').nth(1) else {
                break;
            };
            let (from, to) = under(&format!("{mbx_id}|{mailbox}|w"));
            for e in rows.range(from.as_str()..to.as_str())? {
                let (k, v) = e?;
                match decode::<MailboxCopy>(v.value()) {
                    Ok(c) if matches!(c.state, MailboxCopyState::Reserved { .. }) => {}
                    Ok(c) => each(c),
                    Err(e) => unreadable_row("mailbox copy", k.value(), &e),
                }
            }
            at = under(&format!("{mbx_id}|{mailbox}")).1;
        }
        Ok(())
    }

    /// Set aside and delete what has waited long enough (module docs). `now` is only for the record.
    pub fn age_mailbox_copies(&self, mbx_id: &str, now: u64) -> Result<Aged> {
        let mut aged = Aged::default();
        loop {
            let mut due = Vec::new();
            {
                let txn = self.db.begin_read()?;
                let (runs, counted) = (Running::of(&txn, mbx_id)?, Self::mailbox_time_in(&txn)?);
                Self::each_unsettled(&txn, mbx_id, |c| {
                    if step(&c, runs.0.contains(&c.mailbox_id), counted).is_some() {
                        due.push((c.mailbox_id, c.in_id));
                    }
                })?;
            }
            let Some(some) = due.chunks(AT_ONCE).next() else {
                return Ok(aged);
            };
            let last = due.len() <= AT_ONCE;
            self.age_some(mbx_id, some, now, &mut aged)?;
            if last {
                return Ok(aged);
            }
        }
    }

    fn age_some(
        &self,
        mbx_id: &str,
        due: &[(String, String)],
        now: u64,
        aged: &mut Aged,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        // All of it once more: anything may have changed since it was looked for.
        let (runs, counted) = (Running::of(&txn, mbx_id)?, Self::mailbox_time_in(&txn)?);
        let mut told: BTreeMap<(&str, &str), u64> = BTreeMap::new();
        {
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            for (mailbox, in_id) in due {
                let t = MailboxTarget {
                    mbx_id: mbx_id.into(),
                    mailbox_id: mailbox.clone(),
                };
                let key = waiting_key(&t, in_id);
                let copy = rows
                    .get(key.as_str())?
                    .map(|v| decode::<MailboxCopy>(v.value()));
                let Some(mut c) = copy.transpose()? else {
                    continue;
                };
                let Some(step) = step(&c, runs.0.contains(mailbox), counted) else {
                    continue;
                };
                c.count = Some(Count {
                    from: counted,
                    told: None,
                });
                match step {
                    Step::Begin => {}
                    Step::Stop => c.count = None,
                    Step::SetAside => {
                        let MailboxCopyState::Waiting { held } = c.state else {
                            continue;
                        };
                        c.state = MailboxCopyState::SetAside { since: now, held };
                        *told.entry(("mail_set_aside", mailbox)).or_default() += 1;
                        aged.set_aside += 1;
                    }
                    Step::Delete => {
                        c.count = None;
                        c.state = MailboxCopyState::Deleted {
                            at: now,
                            who: "system".into(),
                        };
                        *told.entry((MAIL_DELETED, mailbox)).or_default() += 1;
                        aged.deleted += 1;
                        rows.remove(key.as_str())?;
                        put_copy(&mut rows, &settled_key(&t, in_id), &c)?;
                        continue;
                    }
                }
                put_copy(&mut rows, &key, &c)?;
            }
        }
        for ((what, mailbox), n) in told {
            let mut e = entry(now, "system", what);
            let row = Self::find_mailbox_in(&txn, mbx_id, |m| m.id == mailbox)?.0;
            e.address = row.map(|m| m.address).unwrap_or_default();
            e.detail = match what {
                MAIL_DELETED => "set aside for 30 days",
                _ => "not delivered for 14 days",
            }
            .into();
            e.count = n;
            Self::log_mailbox_change_in(&txn, mbx_id, e)?;
        }
        txn.commit()?;
        Ok(())
    }
}
