//! Managed mailboxes: what a project's owner is told about its mail, and whether they were
//! (docs/managed-mailboxes-design.md §5.4): that letters are held, set aside or lost, and that the
//! project takes none any more. [`super::mailbox_age`] deletes nothing its owner wasn't told of.
//!
//! - **One notice a project, with everything in it**, made by [`Store::note_mailbox_news`] and at
//!   most one a day; one in six hours if mail was lost or shut out. A stranger who fills a mailbox,
//!   or a mail VM that opens and shuts, makes the numbers larger and not the notices more.
//! - **Told is what the provider took.** The mail edge leases a notice, sends it and says so
//!   ([`Store::mailbox_notice_sent`]); only then are the letters it counted marked, and no others.
//!   If it comes back, the marks go again ([`Store::notice_event_in`]).
//! - A notice that wasn't sent is made anew with what is true then, under another id: a late report
//!   of the old one marks nothing.
//!
//! What is known of a project's notices is one row in [`MAIL_GLOBAL`], which every build has and
//! reads by key only. A table of its own would keep an older build from copying the store.

use super::mail_platform::platform_confirm_domain;
use super::mail_sends::decode;
use super::mailbox_age::HELD_TOLD_AFTER_SECS;
use super::mailbox_held::{put_copy, waiting_key};
use super::mailbox_log::Gone;
use super::mailbox_lost::{self, Run, Untold};
use super::*;
use jkbase_common::mail_edge::{ProviderEvent, ProviderEventKind};
use jkbase_common::mail_inbound::MailboxTarget;
use jkbase_common::mail_notice::{
    NOTICE_LOCAL, NOTICE_TENANT, NoticeItem, NoticeMailbox, NoticeNews,
};
use std::collections::BTreeMap;

/// Between two notices of a project, by counted time.
pub const NOTICE_EVERY_SECS: u64 = 24 * 3600;
/// The same, when mail was lost or the project was shut.
pub const URGENT_NOTICE_EVERY_SECS: u64 = 6 * 3600;
/// The same, when the last one came back for good or was reported as spam.
pub const UNWANTED_NOTICE_EVERY_SECS: u64 = 7 * 24 * 3600;
const LEASE_SECS: u64 = 900;
/// Mailboxes a notice names.
const NAMED: usize = 10;
/// After one that couldn't be sent for now. The provider may have taken it all the same.
const RETRY_SECS: u64 = 3600;
/// Sent notices that are remembered, for what the provider still says of them: two weeks' at least.
const SENT_KEPT: usize = 64;

const BOOKS: &str = "mailbox_notices:";

/// One project's.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Book {
    /// Letters whose entries fell out of the change log ([`super::mailbox_log`]).
    #[serde(default)]
    pub(super) gone: BTreeMap<String, Gone>,
    /// Letters lost, and not told of.
    #[serde(default)]
    lost: Untold,
    #[serde(default)]
    told_shut: bool,
    /// When the last notice went, or was refused for good. Counted time.
    #[serde(default)]
    last: Option<u64>,
    /// The last one couldn't be sent for now, at this counted time.
    #[serde(default)]
    failed: Option<u64>,
    /// The last one came back for good, or was reported as spam.
    #[serde(default)]
    unwanted: bool,
    #[serde(default)]
    open: Option<Open>,
    #[serde(default)]
    sent: Vec<Sent>,
}

/// A notice that is still to be sent.
#[derive(Debug, Serialize, Deserialize)]
struct Open {
    id: String,
    /// Counted time: it tells of what [`tells`] at this.
    made: u64,
    /// By the date.
    #[serde(default)]
    leased_until: Option<u64>,
    news: NoticeNews,
}

impl Open {
    fn leased(&self, now: u64) -> bool {
        // One further ahead is from a clock that was wrong.
        self.leased_until
            .is_some_and(|u| u > now && u - now <= LEASE_SECS)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Sent {
    id: String,
    provider_id: String,
    /// What the letters it told of are marked with.
    told: u64,
    /// The lost letters it told of, but for those found since.
    #[serde(default)]
    lost: Vec<Run>,
    shut: bool,
    /// It came back or was reported as spam: that it was delivered, too, says nothing then.
    #[serde(default)]
    unwanted: bool,
}

/// What a notice made at `made` says of a copy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tells {
    Held,
    SetAside,
}

fn tells(c: &MailboxCopy, made: u64) -> Option<Tells> {
    let count = c.count.filter(|c| c.told.is_none())?;
    match c.state {
        MailboxCopyState::Waiting { .. } => {
            (count.from.saturating_add(HELD_TOLD_AFTER_SECS) <= made).then_some(Tells::Held)
        }
        // Before, not at: more may be set aside at the same reading.
        MailboxCopyState::SetAside { .. } => (count.from < made).then_some(Tells::SetAside),
        _ => None,
    }
}

fn book_key(mbx_id: &str) -> String {
    format!("{BOOKS}{mbx_id}")
}

impl Store {
    pub(super) fn book_in(txn: &impl ReadTxn, mbx_id: &str) -> Result<Book> {
        let t = txn.read_table(MAIL_GLOBAL)?;
        let row = t.get(book_key(mbx_id).as_str())?;
        row.map_or_else(|| Ok(Book::default()), |v| decode(v.value()))
    }

    pub(super) fn put_book_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        book: &Book,
    ) -> Result<()> {
        txn.open_table(MAIL_GLOBAL)?.insert(
            book_key(mbx_id).as_str(),
            serde_json::to_vec(book)?.as_slice(),
        )?;
        Ok(())
    }

    pub(super) fn drop_book_in(txn: &redb::WriteTransaction, mbx_id: &str) -> Result<()> {
        txn.open_table(MAIL_GLOBAL)?
            .remove(book_key(mbx_id).as_str())?;
        Ok(())
    }

    /// The planes that have a book. One that can't be read stays out of it, so its mail waits.
    fn books_in(txn: &impl ReadTxn) -> Result<Vec<(String, Book)>> {
        let mut out = Vec::new();
        let end = format!("{}~", BOOKS);
        for e in txn.read_table(MAIL_GLOBAL)?.range(BOOKS..end.as_str())? {
            let (k, v) = e?;
            match decode(v.value()) {
                Ok(book) => out.push((k.value()[BOOKS.len()..].to_string(), book)),
                Err(e) => super::mail_domains::unreadable_row("mailbox notices", k.value(), &e),
            }
        }
        Ok(out)
    }

    /// A letter was lost: the number to record with it, for [`Store::note_found_in`].
    pub(super) fn note_lost_in(txn: &redb::WriteTransaction, mbx_id: &str) -> Result<u64> {
        let mut book = Self::book_in(txn, mbx_id)?;
        let nth = book.lost.add();
        Self::put_book_in(txn, mbx_id, &book)?;
        Ok(nth)
    }

    /// The lost letter `nth` is there after all: no notice is to tell of it, nor one that comes back.
    pub(super) fn note_found_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        nth: u64,
    ) -> Result<()> {
        let mut book = Self::book_in(txn, mbx_id)?;
        let told = |s: &mut Sent| mailbox_lost::found(&mut s.lost, nth);
        if book.lost.found(nth) || book.sent.iter_mut().any(told) {
            Self::put_book_in(txn, mbx_id, &book)?;
        }
        Ok(())
    }

    fn news_in(
        txn: &impl ReadTxn,
        plane: &MailboxPlane,
        book: &Book,
        at: u64,
    ) -> Result<NoticeNews> {
        let mut by_mailbox: BTreeMap<String, NoticeMailbox> = BTreeMap::new();
        Self::each_unsettled(txn, &plane.mbx_id, |c| {
            let Some(tells) = tells(&c, at) else { return };
            let of = by_mailbox.entry(c.mailbox_id).or_default();
            match tells {
                Tells::Held => of.held += 1,
                Tells::SetAside => of.set_aside += 1,
            }
        })?;
        for (id, of) in &mut by_mailbox {
            let row = Self::find_mailbox_in(txn, &plane.mbx_id, |m| m.id == *id)?.0;
            of.address = row.map(|m| m.address).unwrap_or_default();
        }
        let mut mailboxes: Vec<_> = by_mailbox.into_values().collect();
        mailboxes.sort_by(|a, b| a.address.cmp(&b.address));
        Ok(NoticeNews {
            held: mailboxes.iter().map(|m| m.held).sum(),
            set_aside: mailboxes.iter().map(|m| m.set_aside).sum(),
            lost: book.lost.count(),
            shut: plane.shut && plane.state == PlaneState::On && !book.told_shut,
            more_mailboxes: mailboxes.len().saturating_sub(NAMED) as u64,
            mailboxes: mailboxes.into_iter().take(NAMED).collect(),
        })
    }

    /// See what the owner of `mbx_id` is to be told, and have a notice ready if one is due.
    pub fn note_mailbox_news(&self, mbx_id: &str, now: u64) -> Result<()> {
        let look = |txn: &_| -> Result<Option<(Book, NoticeNews, u64)>> {
            let Some(plane) = Self::plane_by_id_in(txn, mbx_id)? else {
                return Ok(None);
            };
            let (book, at) = (Self::book_in(txn, mbx_id)?, Self::mailbox_time_in(txn)?);
            let news = Self::news_in(txn, &plane, &book, at)?;
            // Open again: the next time it shuts is news.
            let opened = book.told_shut && !plane.shut;
            Ok(
                (opened || book.open.is_some() || news != NoticeNews::default())
                    .then_some((book, news, at)),
            )
        };
        // Nothing to say is the rule: no writer waits for that.
        if look(&self.db.begin_read()?)?.is_none() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        let Some(plane) = Self::plane_by_id_in(&txn, mbx_id)? else {
            return Ok(());
        };
        let (mut book, at) = (Self::book_in(&txn, mbx_id)?, Self::mailbox_time_in(&txn)?);
        let news = Self::news_in(&txn, &plane, &book, at)?;
        book.told_shut &= plane.shut;
        if !book.open.as_ref().is_some_and(|o| o.leased(now)) {
            let every = match (book.unwanted, news.lost > 0 || news.shut) {
                (true, _) => UNWANTED_NOTICE_EVERY_SECS,
                (_, true) => URGENT_NOTICE_EVERY_SECS,
                _ => NOTICE_EVERY_SECS,
            };
            // A reading before the last one: the sum was lost, and begins anew.
            let past = |l: Option<u64>, secs| l.is_none_or(|l| at < l || at - l >= secs);
            let due = past(book.last, every) && past(book.failed, RETRY_SECS);
            let same = |o: &Open| o.news == news && o.made == at;
            if news == NoticeNews::default() || !due {
                book.open = None;
            } else if !book.open.as_ref().is_some_and(same) {
                book.lost.notice();
                book.open = Some(Open {
                    id: auth::generate_mailbox_id("ntc"),
                    made: at,
                    leased_until: None,
                    news,
                });
            }
        }
        Self::put_book_in(&txn, mbx_id, &book)?;
        txn.commit()?;
        Ok(())
    }

    /// Notices for the edge to send, each to be reported before its lease ends.
    pub fn lease_mailbox_notices(
        &self,
        max: usize,
        mail_suffix: &str,
        now: u64,
    ) -> Result<Vec<NoticeItem>> {
        let has_open = |b: &[(String, Book)]| b.iter().any(|(_, b)| b.open.is_some());
        if !has_open(&Self::books_in(&self.db.begin_read()?)?) {
            return Ok(Vec::new());
        }
        let domain = platform_confirm_domain(mail_suffix);
        let ready = |i: PlatformMailIdentity| i.domain == domain && i.notices_ready;
        if !self.get_platform_mail_identity()?.is_some_and(ready)
            || self.get_global_mail_outbound()?.paused.is_some()
        {
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        let txn = self.db.begin_write()?;
        for (mbx_id, mut book) in Self::books_in(&txn)? {
            if items.len() >= max {
                break;
            }
            let Some(open) = book.open.as_mut().filter(|o| !o.leased(now)) else {
                continue;
            };
            if open.news.lost != book.lost.noticed() {
                // A letter it calls lost was found since. The next round makes another.
                book.open = None;
                Self::put_book_in(&txn, &mbx_id, &book)?;
                continue;
            }
            let Some(plane) = Self::plane_by_id_in(&txn, &mbx_id)? else {
                continue;
            };
            let owner: Option<Tenant> = {
                let t = txn.open_table(TENANTS)?;
                let row = t.get(plane.tenant_id.as_str())?;
                row.map(|v| decode(v.value())).transpose()?
            };
            let to = owner.and_then(|o| {
                let there = jkbase_common::mail_address::canonical_address(&o.email).is_some();
                there.then_some(o.email)
            });
            let Some(to) = to else {
                tracing::warn!(project = %plane.project_id,
                    "a notice about held mail has nowhere to go: the owner has no mail address");
                continue;
            };
            let until = now + LEASE_SECS;
            open.leased_until = Some(until);
            items.push(NoticeItem {
                notice_id: open.id.clone(),
                to,
                from: format!("{NOTICE_LOCAL}@{domain}"),
                project: plane.project_id,
                news: open.news.clone(),
                provider_tenant: NOTICE_TENANT.into(),
                configuration_set: NOTICE_TENANT.into(),
                lease_until: until,
            });
            Self::put_book_in(&txn, &mbx_id, &book)?;
        }
        txn.commit()?;
        Ok(items)
    }

    /// The provider took the notice: its letters are told of.
    pub fn mailbox_notice_sent(&self, id: &str, provider_id: &str) -> Result<ReportOutcome> {
        if provider_id.is_empty() || provider_id.len() > 256 {
            return Ok(ReportOutcome::Rejected);
        }
        let txn = self.db.begin_write()?;
        for (mbx_id, mut book) in Self::books_in(&txn)? {
            if book.sent.iter().any(|s| s.id == id) {
                return Ok(ReportOutcome::AlreadyDone);
            }
            let Some(open) = book.open.take_if(|o| o.id == id) else {
                continue;
            };
            let told = Self::mailbox_time_in(&txn)?;
            Self::mark_in(&txn, &mbx_id, |c| {
                let tells = tells(c, open.made).is_some();
                if let (true, Some(count)) = (tells, &mut c.count) {
                    count.told = Some(told);
                }
                tells
            })?;
            book.told_shut |= open.news.shut;
            book.last = Some(told);
            book.sent.push(Sent {
                id: open.id,
                provider_id: provider_id.into(),
                told,
                lost: book.lost.told(),
                shut: open.news.shut,
                unwanted: false,
            });
            let old = book.sent.len().saturating_sub(SENT_KEPT);
            book.sent.drain(..old);
            Self::put_book_in(&txn, &mbx_id, &book)?;
            txn.commit()?;
            return Ok(ReportOutcome::Applied);
        }
        Ok(ReportOutcome::Rejected)
    }

    /// The notice wasn't sent, and the mail waits. The next is made in an hour; if the provider
    /// won't have it (`permanent`), when it is due.
    pub fn mailbox_notice_failed(&self, id: &str, permanent: bool) -> Result<ReportOutcome> {
        let txn = self.db.begin_write()?;
        for (mbx_id, mut book) in Self::books_in(&txn)? {
            if book.open.take_if(|o| o.id == id).is_none() {
                continue;
            }
            let at = Some(Self::mailbox_time_in(&txn)?);
            if permanent {
                tracing::error!(%mbx_id, "a notice about held mail was refused; the mail is kept");
                book.last = at;
            } else {
                book.failed = at;
            }
            Self::put_book_in(&txn, &mbx_id, &book)?;
            txn.commit()?;
            return Ok(ReportOutcome::Applied);
        }
        Ok(ReportOutcome::Rejected)
    }

    /// What the provider says later of a message no send has. `false`: it is no notice.
    pub(super) fn notice_event_in(
        txn: &redb::WriteTransaction,
        ev: &ProviderEvent,
    ) -> Result<bool> {
        for (mbx_id, mut book) in Self::books_in(txn)? {
            let mine = |s: &Sent| s.provider_id == ev.provider_message_id;
            let Some(i) = book.sent.iter().position(mine) else {
                continue;
            };
            match &ev.kind {
                ProviderEventKind::Bounce { .. } | ProviderEventKind::Reject => {
                    // Nobody has read it. It stays in the list, so that this counts once.
                    let sent = &mut book.sent[i];
                    let (lost, shut) = (std::mem::take(&mut sent.lost), sent.shut);
                    sent.shut = false;
                    let told = sent.told;
                    Self::mark_in(txn, &mbx_id, |c| {
                        let its = c.count.filter(|c| c.told == Some(told));
                        if let (Some(_), Some(count)) = (its, &mut c.count) {
                            count.told = None;
                        }
                        its.is_some()
                    })?;
                    book.lost.untell(lost);
                    book.told_shut &= !shut;
                    if !matches!(
                        ev.kind,
                        ProviderEventKind::Bounce {
                            permanent: false,
                            ..
                        }
                    ) {
                        book.sent[i].unwanted = true;
                        book.unwanted = true;
                    }
                    tracing::error!(%mbx_id, "a notice about held mail came back; the mail is kept");
                }
                ProviderEventKind::Complaint { .. } => {
                    book.sent[i].unwanted = true;
                    book.unwanted = true;
                }
                // The newest only: an older one's news is late.
                ProviderEventKind::Delivery { .. } => {
                    book.unwanted &= book.sent[i].unwanted || i + 1 < book.sent.len();
                }
                ProviderEventKind::DeliveryDelay { .. } | ProviderEventKind::Other { .. } => {
                    return Ok(true);
                }
            }
            Self::put_book_in(txn, &mbx_id, &book)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Change every unsettled copy of the plane that `change` says it did.
    fn mark_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        mut change: impl FnMut(&mut MailboxCopy) -> bool,
    ) -> Result<()> {
        let mut changed = Vec::new();
        Self::each_unsettled(txn, mbx_id, |mut c| {
            if change(&mut c) {
                changed.push(c);
            }
        })?;
        let mut rows = txn.open_table(MAIL_INBOUND)?;
        for c in changed {
            let t = MailboxTarget {
                mbx_id: mbx_id.into(),
                mailbox_id: c.mailbox_id.clone(),
            };
            put_copy(&mut rows, &waiting_key(&t, &c.in_id), &c)?;
        }
        Ok(())
    }
}
