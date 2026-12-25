//! Managed mailboxes: a project's change log (docs/managed-mailboxes-design.md §8.3), its last
//! [`Store::MAILBOX_LOG_KEPT`] entries.
//!
//! **Letters don't push it out.** An entry about letters joins the one of the same day, mailbox and
//! person: it counts them. A mail server that loses thousands of them writes a few lines.
//!
//! **Nor does mail that is gone for good drop out of it unseen.** When such an entry is the oldest
//! and must go, its letters are added to a sum of their own ([`Gone`]), which is shown as the
//! oldest entry of all.

use super::mail_domains::decode;
use super::mailbox_plane::{entry, under};
use super::*;
use crate::mail::policy::day_of;

pub(super) const MAIL_LOST: &str = "mail_lost";
pub(super) const MAIL_DELETED: &str = "mail_deleted";

/// Letters whose entries are no longer kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Gone {
    count: u64,
    /// Of the last of those entries.
    until: u64,
}

impl Store {
    pub(super) fn log_mailbox_change_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        e: MailboxChangeEntry,
    ) -> Result<()> {
        let mut dropped: Vec<MailboxChangeEntry> = Vec::new();
        {
            let mut t = txn.open_table(MAILBOX_LOG)?;
            let (lo, hi) = under(mbx_id);
            if e.count > 0
                && let Some((key, joined)) = Self::entry_to_join(&t, (&lo, &hi), &e)?
            {
                t.insert(key.as_str(), serde_json::to_vec(&joined)?.as_slice())?;
                return Ok(());
            }
            let seq = match t.range(lo.as_str()..hi.as_str())?.next_back() {
                Some(last) => u64::from_str_radix(&last?.0.value()[lo.len()..], 16)? + 1,
                None => 0,
            };
            t.insert(
                format!("{lo}{seq:016x}").as_str(),
                serde_json::to_vec(&e)?.as_slice(),
            )?;
            let oldest = format!(
                "{lo}{:016x}",
                (seq + 1).saturating_sub(Self::MAILBOX_LOG_KEPT)
            );
            for old in t.extract_from_if(lo.as_str()..oldest.as_str(), |_, _| true)? {
                // One that can't be read is no entry about letters that this build wrote.
                dropped.extend(decode::<MailboxChangeEntry>(old?.1.value()).ok());
            }
        }
        dropped.retain(|e| [MAIL_LOST, MAIL_DELETED].contains(&e.what.as_str()));
        if dropped.is_empty() {
            return Ok(());
        }
        let mut book = Self::book_in(txn, mbx_id)?;
        for e in dropped {
            let gone = book.gone.entry(e.what).or_default();
            // One from before letters were counted is about one.
            gone.count = gone.count.saturating_add(e.count.max(1));
            gone.until = gone.until.max(e.at_unix);
        }
        Self::put_book_in(txn, mbx_id, &book)
    }

    /// The entry of the same day that `e` belongs to, with `e` in it.
    fn entry_to_join(
        t: &impl ReadableTable<&'static str, &'static [u8]>,
        (lo, hi): (&str, &str),
        e: &MailboxChangeEntry,
    ) -> Result<Option<(String, MailboxChangeEntry)>> {
        for old in t.range(lo..hi)?.rev() {
            let (key, old) = old?;
            let Ok(mut old) = decode::<MailboxChangeEntry>(old.value()) else {
                continue;
            };
            if day_of(old.at_unix) != day_of(e.at_unix) {
                return Ok(None);
            }
            if old.count > 0 && (&old.who, &old.what, &old.address) == (&e.who, &e.what, &e.address)
            {
                old.count = old.count.saturating_add(e.count);
                old.detail = e.detail.clone();
                return Ok(Some((key.value().to_string(), old)));
            }
        }
        Ok(None)
    }

    /// The project's last `limit` changes, newest first; after the very oldest, in one entry each,
    /// what is no longer kept of lost and of deleted mail.
    pub fn mailbox_changes(
        &self,
        project_id: &str,
        limit: usize,
    ) -> Result<Vec<MailboxChangeEntry>> {
        let txn = self.db.begin_read()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(Vec::new());
        };
        let (lo, hi) = under(&plane.mbx_id);
        let t = txn.open_table(MAILBOX_LOG)?;
        let mut rows = t.range(lo.as_str()..hi.as_str())?.rev();
        let mut out = Vec::new();
        for e in rows.by_ref().take(limit) {
            out.push(decode(e?.1.value())?);
        }
        if rows.next().is_none() {
            for (what, gone) in Self::book_in(&txn, &plane.mbx_id)?.gone {
                let mut e = entry(gone.until, "system", &what);
                e.detail = "older entries are no longer kept".into();
                e.count = gone.count;
                out.push(e);
            }
        }
        Ok(out)
    }
}
