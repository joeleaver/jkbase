//! Managed mailboxes: the notices that tell who wrote a letter that it failed
//! (docs/managed-mailboxes-design.md §6.3). They are made here, in the transaction that records the
//! failure, and wait until the writer's mail VM has them ([`crate::mail::letter_notices`]).
//!
//! - **Whose it is, is what the gate recorded** ([`SendRecord::mailbox`]): the mailbox's own id, never
//!   an address. An alias that moved to a colleague takes no notice along, and a mailbox that is purged
//!   takes its notices with it.
//! - **One for each letter and recipient.** The mark that says so is among the send's `outcomes`, which
//!   every build keeps, and is written with the notice. So whatever is reported again, or anew in
//!   other words, makes no second one.
//! - **A flood stays small.** [`LETTER_NOTICES_WAITING`] wait for a mailbox; more are counted in a last
//!   one that says how many. While one with a final count still waits, that last one goes on counting,
//!   so there are never more than two of them. Colleagues have their own.
//! - They wait as long as the send log has the letter, and then are given up.
//!
//! The rows are in [`MAIL_GLOBAL`], which every build has and reads by key only: a table of their own
//! would keep an older build from copying the store. Their keys are
//! `letter_notice:{project}:{mailbox id}:{time}:{id}`, or `…:~` for the last one.

use super::mail_domains::unreadable_row;
use super::mail_sends::{SEND_RETENTION_SECS, SendRecord, decode};
use super::*;
use jkbase_common::mail_edge::Stream;
use jkbase_common::mail_words::plain_words;
use std::collections::{BTreeMap, BTreeSet};

/// That wait for one mailbox, beside the one that counts the rest.
pub const LETTER_NOTICES_WAITING: usize = 100;
/// Of the other side's words.
pub const LETTER_NOTICE_SAID_MAX: usize = 300;

/// The kind of a [`SendRecord`] outcome that says: its writer has, or had, a notice about this one.
pub(super) const LETTER_NOTICED: &str = "noticed";

const ROWS: &str = "letter_notice:";
/// After every time.
const REST: &str = "~";

/// How a letter failed for one recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LetterFailure {
    /// It never left us: expired, stopped, lost, or refused by the provider at once.
    NotSent,
    /// The recipient's server refused it for good.
    Bounced,
    /// Something came back that isn't a refusal for good; it may be an automatic reply.
    SentBack,
    /// The provider took it and then wouldn't send it.
    Rejected,
    /// The recipient was taken off it, as mail to them bounces too often.
    TakenOff,
    /// The edge gave it up, but its record is a newer build's, which may know more.
    Unsure,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterNotice {
    /// Random: the notice's `Message-ID`, by which the mail program knows one that comes twice.
    pub id: String,
    pub mailbox: String,
    /// Empty in one that only counts, as `from` is.
    pub recipient: String,
    /// As which of its addresses the mailbox wrote.
    pub from: String,
    /// When the letter was accepted; the first, if it counts several.
    pub written_unix: u64,
    /// When it failed; the last.
    pub at_unix: u64,
    pub why: LetterFailure,
    /// Our own reason, or what the other side said: a stranger's words, made plain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub said: Option<String>,
    /// Not 0: this many failures that had no room for a notice of their own.
    #[serde(default)]
    pub more: u64,
    /// Its count is final, as it is about to be told: what fails now is counted in another.
    #[serde(default)]
    pub closed: bool,
}

/// The mailboxes of a project that have notices and take mail.
#[derive(Debug)]
pub struct LetterNotices {
    pub plane: MailboxPlane,
    /// And how many each has. The one whose notice waited longest comes first.
    pub of: Vec<(Mailbox, usize)>,
}

fn of_project(project_id: &str) -> (String, String) {
    (
        format!("{ROWS}{project_id}:"),
        format!("{ROWS}{project_id};"),
    )
}

fn of_mailbox(project_id: &str, mailbox: &str) -> (String, String) {
    (
        format!("{ROWS}{project_id}:{mailbox}:"),
        format!("{ROWS}{project_id}:{mailbox};"),
    )
}

fn key(project_id: &str, n: &LetterNotice) -> String {
    let (lo, _) = of_mailbox(project_id, &n.mailbox);
    lo + &n.place()
}

impl LetterNotice {
    /// Its place among those of its mailbox, for [`Store::next_letter_notice`].
    pub fn place(&self) -> String {
        match self.more > 0 && !self.closed {
            true => REST.into(),
            false => format!("{:020}:{}", self.at_unix, self.id),
        }
    }
}

fn new_id() -> String {
    auth::generate_mailbox_id("lfn")
}

/// Those of a send's `outcomes` that the provider told, for the owner's log.
pub fn provider_outcomes(outcomes: BTreeSet<String>) -> Vec<String> {
    let ours = |o: &String| o.starts_with(LETTER_NOTICED);
    outcomes.into_iter().filter(|o| !ours(o)).collect()
}

impl Store {
    /// The letter `rec` failed for `recipients`: a notice to its writer for each of whom it hasn't
    /// told yet. The marks are only made in `rec`, which the caller writes in `txn` too if this says
    /// that there are new ones. An app's send has none.
    pub(super) fn note_letter_failed_in<'a, 'b>(
        txn: &redb::WriteTransaction,
        rec: &mut SendRecord,
        recipients: impl IntoIterator<Item = &'a String>,
        why: LetterFailure,
        said: impl Fn(&str) -> Option<&'b str>,
        now: u64,
    ) -> Result<bool> {
        if rec.stream != Stream::Personal {
            return Ok(false);
        }
        let Some(mailbox) = rec.mailbox.clone() else {
            tracing::error!(send_id = %rec.send_id, "a letter failed that names no writer to tell");
            return Ok(false);
        };
        let mut fresh = Vec::new();
        for r in recipients {
            if rec.outcomes.insert(format!("{LETTER_NOTICED}:{r}")) {
                fresh.push(r);
            }
        }
        if fresh.is_empty() {
            return Ok(false);
        }
        let mut t = txn.open_table(MAIL_GLOBAL)?;
        let (lo, _) = of_mailbox(&rec.project_id, &mailbox);
        let rest = format!("{lo}{REST}");
        let mut waiting = t.range(lo.as_str()..rest.as_str())?.count();
        let mut over = 0;
        for r in fresh {
            if waiting >= LETTER_NOTICES_WAITING {
                over += 1;
                continue;
            }
            waiting += 1;
            let said = said(r).map(|s| plain_words(s, LETTER_NOTICE_SAID_MAX));
            let n = LetterNotice {
                id: new_id(),
                mailbox: mailbox.clone(),
                recipient: r.clone(),
                from: rec.from.clone(),
                written_unix: rec.created_unix,
                at_unix: now,
                why,
                said: said.filter(|s| !s.is_empty()),
                more: 0,
                closed: false,
            };
            t.insert(
                key(&rec.project_id, &n).as_str(),
                serde_json::to_vec(&n)?.as_slice(),
            )?;
        }
        if over > 0 {
            let new = LetterNotice {
                id: new_id(),
                mailbox,
                recipient: String::new(),
                from: String::new(),
                written_unix: rec.created_unix,
                at_unix: now,
                why: LetterFailure::Unknown,
                said: None,
                more: 0,
                closed: false,
            };
            let before = match t.get(rest.as_str())? {
                Some(v) => decode(v.value()),
                None => Ok(new),
            };
            let mut n: LetterNotice = match before {
                Ok(n) => n,
                // It says already that there are more, and stays as it is.
                Err(e) => {
                    unreadable_row("letter notice", &rest, &e);
                    return Ok(true);
                }
            };
            n.more = n.more.saturating_add(over);
            n.written_unix = n.written_unix.min(rec.created_unix);
            n.at_unix = now;
            t.insert(rest.as_str(), serde_json::to_vec(&n)?.as_slice())?;
        }
        Ok(true)
    }

    /// Write `rec`'s outcomes and nothing else of it: also into the record of a letter whose state
    /// only a newer build understands, which stays as it is.
    pub(super) fn put_outcomes_in(txn: &redb::WriteTransaction, rec: &SendRecord) -> Result<()> {
        let mut t = txn.open_table(MAIL_SENDS)?;
        let row: Option<serde_json::Value> = match t.get(rec.send_id.as_str())? {
            Some(v) => Some(decode(v.value())?),
            None => None,
        };
        let mut row = row.context("a send without a record")?;
        row["outcomes"] = serde_json::to_value(&rec.outcomes)?;
        t.insert(rec.send_id.as_str(), serde_json::to_vec(&row)?.as_slice())?;
        Ok(())
    }

    /// The projects that have any.
    pub fn letter_notice_projects(&self) -> Result<Vec<String>> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(MAIL_GLOBAL)?;
        let (mut from, end) = (ROWS.to_string(), format!("{ROWS}~"));
        let mut out = Vec::new();
        while let Some(e) = t.range(from.as_str()..end.as_str())?.next() {
            let e = e?;
            let rest = &e.0.value()[ROWS.len()..];
            let project = rest.split(':').next().unwrap_or_default().to_string();
            from = of_project(&project).1;
            out.push(project);
        }
        Ok(out)
    }

    /// Who of a project can be told something now. The notices of a mailbox that is gone for good go with it:
    /// nobody else may have them. One that was deleted may come back, and its notices wait.
    pub fn letter_notices(&self, project_id: &str) -> Result<Option<LetterNotices>> {
        let txn = self.db.begin_read()?;
        let Some(plane) = Self::plane_bound_in(&txn, project_id)? else {
            return Ok(None);
        };
        // When the oldest failed, and how many there are.
        let mut by_mailbox: BTreeMap<String, (u64, usize)> = BTreeMap::new();
        let (lo, hi) = of_project(project_id);
        for e in txn
            .open_table(MAIL_GLOBAL)?
            .range(lo.as_str()..hi.as_str())?
        {
            let (k, v) = e?;
            match decode::<LetterNotice>(v.value()) {
                Ok(n) => {
                    let of = by_mailbox.entry(n.mailbox).or_insert((n.at_unix, 0));
                    of.0 = of.0.min(n.at_unix);
                    of.1 += 1;
                }
                Err(e) => unreadable_row("letter notice", k.value(), &e),
            }
        }
        let (mut of, mut gone) = (Vec::new(), Vec::new());
        for (id, (oldest, count)) in by_mailbox {
            match Self::find_mailbox_in(&txn, &plane.mbx_id, |m| m.id == id)? {
                (Some(m), _) if takes_mail(&m) => of.push((oldest, (m, count))),
                (Some(_), _) | (None, true) => {}
                (None, false) => gone.push(id),
            }
        }
        drop(txn);
        for id in gone {
            self.drop_gone_letter_notices(&plane, &id)?;
        }
        of.sort_by_key(|(oldest, _)| *oldest);
        let of = of.into_iter().map(|(_, m)| m).collect();
        Ok(Some(LetterNotices { plane, of }))
    }

    /// The notice of `mailbox` that comes after the [`LetterNotice::place`] `after`, else its first,
    /// as it goes; and the mailbox as it is now. `None` if there is none, or if `plane` isn't the
    /// project's any more or the mailbox takes no mail.
    pub fn next_letter_notice(
        &self,
        plane: &MailboxPlane,
        mailbox: &str,
        after: Option<&str>,
    ) -> Result<Option<(Mailbox, LetterNotice)>> {
        let project = &plane.project_id;
        let txn = self.db.begin_read()?;
        let now = Self::plane_bound_in(&txn, project)?;
        let same = |p: &MailboxPlane| p.mbx_id == plane.mbx_id && p.state == PlaneState::On;
        if !now.is_some_and(|p| same(&p)) {
            return Ok(None);
        }
        let (found, _) = Self::find_mailbox_in(&txn, &plane.mbx_id, |m| m.id == mailbox)?;
        let Some(found) = found.filter(takes_mail) else {
            return Ok(None);
        };
        let (mut first, mut next, mut counted) = (None, None, false);
        let (lo, hi) = of_mailbox(project, mailbox);
        let t = txn.open_table(MAIL_GLOBAL)?;
        for e in t.range(lo.as_str()..hi.as_str())? {
            let (k, v) = e?;
            let n = match decode::<LetterNotice>(v.value()) {
                Ok(n) => n,
                Err(e) => {
                    unreadable_row("letter notice", k.value(), &e);
                    continue;
                }
            };
            // The open one is the last there is.
            if n.more > 0 && !n.closed && counted {
                break;
            }
            counted |= n.closed;
            if after.is_some_and(|a| &k.value()[lo.len()..] > a) {
                next = Some(n);
                break;
            }
            first = first.or(Some(n));
        }
        drop((t, txn));
        let Some(n) = next.or(first) else {
            return Ok(None);
        };
        let n = self.close_letter_notice(project, &n)?;
        Ok(n.map(|n| (found, n)))
    }

    fn drop_gone_letter_notices(&self, plane: &MailboxPlane, mailbox: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        let same = Self::plane_bound_in(&txn, &plane.project_id)?;
        let there = Self::find_mailbox_in(&txn, &plane.mbx_id, |m| m.id == mailbox)?;
        if same.is_none_or(|p| p.mbx_id != plane.mbx_id) || there != (None, false) {
            return Ok(());
        }
        let (lo, hi) = of_mailbox(&plane.project_id, mailbox);
        txn.open_table(MAIL_GLOBAL)?
            .retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
        txn.commit()?;
        tracing::info!(project = %plane.project_id, %mailbox,
            "notices about letters that failed end with their writer's mailbox");
        Ok(())
    }

    /// What is free in a mailbox by its VM's last report; `None` if it takes no mail now.
    pub fn mailbox_room(&self, mbx_id: &str, mailbox_id: &str) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        let (m, _) = Self::find_mailbox_in(&txn, mbx_id, |m| m.id == mailbox_id)?;
        Ok(m.filter(takes_mail).map(|m| {
            let room = m.quota_bytes.saturating_sub(m.used_bytes);
            room.saturating_sub(m.queued_bytes)
        }))
    }

    /// Before a notice is offered to the VM: it as it goes, now and however often it has to go again.
    /// `None` if it isn't there any more.
    pub(super) fn close_letter_notice(
        &self,
        project_id: &str,
        n: &LetterNotice,
    ) -> Result<Option<LetterNotice>> {
        if n.more == 0 || n.closed {
            return Ok(Some(n.clone()));
        }
        let txn = self.db.begin_write()?;
        let closed = {
            let mut t = txn.open_table(MAIL_GLOBAL)?;
            let open: Option<LetterNotice> = match t.remove(key(project_id, n).as_str())? {
                Some(v) => Some(decode(v.value())?),
                None => None,
            };
            let Some(mut n) = open.filter(|o| o.id == n.id) else {
                return Ok(None);
            };
            n.closed = true;
            t.insert(
                key(project_id, &n).as_str(),
                serde_json::to_vec(&n)?.as_slice(),
            )?;
            n
        };
        txn.commit()?;
        Ok(Some(closed))
    }

    /// The writer's mail VM has it.
    pub fn letter_notice_delivered(&self, project_id: &str, told: &LetterNotice) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(MAIL_GLOBAL)?
            .remove(key(project_id, told).as_str())?;
        txn.commit()
    }

    pub(super) fn drop_letter_notices_in(
        txn: &redb::WriteTransaction,
        project_id: &str,
    ) -> Result<()> {
        let (lo, hi) = of_project(project_id);
        txn.open_table(MAIL_GLOBAL)?
            .retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
        Ok(())
    }

    /// Give up those that have waited as long as the send log keeps a letter. One that this build
    /// can't read stays.
    pub(super) fn gc_letter_notices_in(txn: &redb::WriteTransaction, now: u64) -> Result<usize> {
        let old = now.saturating_sub(SEND_RETENTION_SECS);
        let end = format!("{ROWS}~");
        let mut t = txn.open_table(MAIL_GLOBAL)?;
        let gone = t
            .extract_from_if(ROWS..end.as_str(), |_, v| {
                decode::<LetterNotice>(v).is_ok_and(|n| n.at_unix < old)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .len();
        if gone > 0 {
            tracing::warn!(
                gone,
                "notices about letters that failed were never delivered"
            );
        }
        Ok(gone)
    }
}

/// Suspended is fine: only signing in is stopped.
fn takes_mail(m: &Mailbox) -> bool {
    !matches!(m.state, MailboxState::Deleted | MailboxState::Unknown)
}
