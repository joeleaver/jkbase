//! Managed mailboxes: the record of every copy accepted for a mailbox, from before the `250` until
//! 30 days after it was settled (docs/managed-mailboxes-design.md §5.4).
//!
//! The edge drops a copy only when this says that it was delivered, deleted by its owner, purged
//! with its mailbox, or lost. So a record lives as long as its copy may:
//!
//! - Nothing removes an unsettled one but the purge of its mailbox or project, which leaves a
//!   record of its own ([`Store::mailbox_purged`]), in the same transaction.
//! - A settled one is kept 30 days **from settling**, and a day more in which every cleanup agrees
//!   that they are over: an edge that missed the answer on day 43 must
//!   hear "delivered" on its next try.
//! - It goes by the host's own ids, never by the address or the project's name: an alias that moved,
//!   a domain that was lost or the project's next owner change nothing.
//!
//! The rows are in [`MAIL_INBOUND`] beside the app's, whose keys begin with `in_` and which alone are
//! in the index that the app's log, teardown and cleanup go by. No table of their own: a build that
//! meets one it doesn't know can't copy the store any more. The keys are
//! `{mbx_id}|{mailbox id}|w|{in_id}` until settled and `…|s|…` after, so that what a mailbox still
//! has to get is one short range, summed at every `RCPT` rather than counted beside the rows.

use super::mail_domains::unreadable_row;
use super::mail_inbound::{INBOUND_RETENTION_SECS, InboundSettle, daily_key, valid_in_id};
use super::mail_inbound_gate::RESERVATION_TTL_SECS;
use super::mail_sends::decode;
use super::mailbox_age::Count;
use super::mailbox_log::MAIL_LOST;
use super::mailbox_plane::{entry, under};
use super::*;
use jkbase_common::mail_inbound::{DeliverResponse, MailboxTarget};

/// Where every key of a mailbox's copy lies: `mbx-…`.
const ALL: (&str, &str) = ("mbx-", "mbx.");
/// A settled time further ahead than this is from a clock that was wrong.
const CLOCK_SLACK_SECS: u64 = 86_400;
/// How long every cleanup must have found a settled record past its time before it goes: one that ran
/// while the clock was wrong doesn't end it.
const PAST_FOR_SECS: u64 = 86_400;

/// Why a copy waits after a try.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldWhy {
    /// The VM doesn't know the mailbox.
    Refused,
    /// It doesn't fit now, and wasn't offered.
    NoRoom,
    /// Anything else.
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub why: HeldWhy,
    /// When the first try failed, whatever the reasons since.
    pub since: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MailboxCopyState {
    /// Before the `250`: its room and its place in the daily cap, counted on `day`.
    Reserved {
        day: u64,
    },
    /// Accepted, not yet delivered; `held` once a try has failed.
    Waiting {
        #[serde(default)]
        held: Option<Held>,
    },
    /// Not tried any more until somebody asks for it ([`Store::retry_mailbox_copy`]).
    SetAside {
        since: u64,
        #[serde(default)]
        held: Option<Held>,
    },
    Delivered {
        at: u64,
    },
    /// By `who`, instead of being delivered.
    Deleted {
        at: u64,
        who: String,
    },
    /// Its message was lost on the host before it could be delivered; `nth` of the project's, by
    /// which its owner is told of it ([`super::mailbox_lost`]).
    Lost {
        at: u64,
        #[serde(default)]
        nth: Option<u64>,
    },
    /// A newer build's: never written over.
    #[serde(other)]
    Unknown,
}

/// One message for one mailbox, however many of its addresses it was sent to. Envelope only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxCopy {
    pub in_id: String,
    pub mailbox_id: String,
    /// The addresses the sender used, as received.
    pub recipients: Vec<String>,
    pub envelope_from: String,
    pub remote_ip: String,
    pub size: u64,
    /// When it was accepted; while reserved, when that was.
    pub created_unix: u64,
    /// Since when each cleanup has found it past its time ([`PAST_FOR_SECS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub past_since: Option<u64>,
    /// How long it has waited as it does now ([`super::mailbox_age`]). Whatever changes `state` to
    /// another kind takes it away, so that the time begins anew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<Count>,
    #[serde(flatten)]
    pub state: MailboxCopyState,
}

/// How a copy ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxCopyEnd {
    Delivered,
    Deleted { who: String },
    Lost,
}

/// What to do with a copy the edge hands over.
#[derive(Debug)]
pub enum MailboxDelivery {
    Ready(Box<ReadyCopy>),
    /// Nothing to deliver now, or ever: what the edge is told.
    Answer(DeliverResponse),
}

/// To deliver, to the main address of `mailbox` in the VM of `plane`: whose state is for the caller
/// to judge, as is whether the copy fits in `room`.
#[derive(Debug)]
pub struct ReadyCopy {
    pub copy: MailboxCopy,
    pub mailbox: Mailbox,
    pub plane: MailboxPlane,
    /// What is free by the VM's last report. Other copies that wait aren't taken off: they would
    /// hold up each other. Nor are copies delivered since that report, so it has to be a fresh one.
    pub room: u64,
}

/// A target from the edge becomes part of a key.
pub(super) fn valid_target(t: &MailboxTarget) -> bool {
    auth::is_mailbox_id("mbx", &t.mbx_id) && auth::is_mailbox_id("mb", &t.mailbox_id)
}

fn of_mailbox(t: &MailboxTarget) -> String {
    format!("{}|{}", t.mbx_id, t.mailbox_id)
}

/// A mailbox's counter in [`MAIL_INBOUND_DAILY`]. No project's: their names have no `|`.
pub(super) fn mailbox_daily_key(t: &MailboxTarget, day: u64) -> String {
    daily_key(&of_mailbox(t), day)
}

pub(super) fn waiting_key(t: &MailboxTarget, in_id: &str) -> String {
    format!("{}|w|{in_id}", of_mailbox(t))
}

pub(super) fn settled_key(t: &MailboxTarget, in_id: &str) -> String {
    format!("{}|s|{in_id}", of_mailbox(t))
}

/// Set aside, or asked for again: the time it has waited begins anew.
fn restarts(was: &MailboxCopyState, is: &MailboxCopyState) -> bool {
    use MailboxCopyState::{SetAside, Waiting};
    matches!(
        (was, is),
        (
            Waiting { held: Some(_) } | SetAside { .. },
            Waiting { held: None }
        ) | (Waiting { .. }, SetAside { .. })
    )
}

pub(super) type Rows<'a> = redb::Table<'a, &'static str, &'static [u8]>;

pub(super) fn put_copy(rows: &mut Rows, key: &str, c: &MailboxCopy) -> Result<()> {
    anyhow::ensure!(
        c.state != MailboxCopyState::Unknown,
        "copy {} is a newer version's",
        c.in_id
    );
    rows.insert(key, serde_json::to_vec(c)?.as_slice())?;
    Ok(())
}

pub(super) fn copy_in(
    rows: &impl ReadableTable<&'static str, &'static [u8]>,
    t: &MailboxTarget,
    in_id: &str,
) -> Result<Option<MailboxCopy>> {
    for key in [waiting_key(t, in_id), settled_key(t, in_id)] {
        if let Some(v) = rows.get(key.as_str())? {
            return Ok(Some(decode(v.value())?));
        }
    }
    Ok(None)
}

impl Store {
    pub fn mailbox_copy(&self, t: &MailboxTarget, in_id: &str) -> Result<Option<MailboxCopy>> {
        copy_in(&self.db.begin_read()?.open_table(MAIL_INBOUND)?, t, in_id)
    }

    /// Bytes accepted for the mailbox and not delivered: reserved, held and set aside ones too.
    pub(super) fn undelivered_in(txn: &impl ReadTxn, t: &MailboxTarget) -> Result<u64> {
        /// Of any build's row.
        #[derive(Deserialize)]
        struct Sized {
            size: u64,
        }
        let (lo, hi) = under(&format!("{}|w", of_mailbox(t)));
        let mut sum = 0u64;
        for e in txn
            .read_table(MAIL_INBOUND)?
            .range(lo.as_str()..hi.as_str())?
        {
            sum = sum.saturating_add(decode::<Sized>(e?.1.value())?.size);
        }
        Ok(sum)
    }

    /// Every accepted copy of the plane's mailboxes that isn't settled, set aside ones too: mailbox
    /// by mailbox.
    pub fn undelivered_copies(&self, mbx_id: &str) -> Result<Vec<MailboxCopy>> {
        let txn = self.db.begin_read()?;
        let (lo, hi) = under(mbx_id);
        let mut out = Vec::new();
        for e in txn
            .open_table(MAIL_INBOUND)?
            .range(lo.as_str()..hi.as_str())?
        {
            let (k, v) = e?;
            if k.value().split('|').nth(2) != Some("w") {
                continue;
            }
            match decode::<MailboxCopy>(v.value()) {
                Ok(c) if matches!(c.state, MailboxCopyState::Reserved { .. }) => {}
                Ok(c) => out.push(c),
                Err(e) => unreadable_row("mailbox copy", k.value(), &e),
            }
        }
        Ok(out)
    }

    /// Decide on a copy the edge hands over, by its ids alone.
    pub fn mailbox_delivery(&self, t: &MailboxTarget, in_id: &str) -> Result<MailboxDelivery> {
        let answer = |a| Ok(MailboxDelivery::Answer(a));
        let later = |why: &str| Ok(MailboxDelivery::Answer(DeliverResponse::retry(why)));
        let txn = self.db.begin_read()?;
        if Self::mailbox_purged_in(&txn, &t.mbx_id, &t.mailbox_id)? {
            return answer(DeliverResponse::Purged);
        }
        let copy = match valid_target(t) && valid_in_id(in_id) {
            true => copy_in(&txn.open_table(MAIL_INBOUND)?, t, in_id)?,
            false => None,
        };
        let Some(copy) = copy else {
            tracing::error!(%in_id, mbx = ?t.mbx_id, mailbox = ?t.mailbox_id,
                "a mailbox's copy has no record; the edge keeps it");
            return answer(DeliverResponse::Hold {
                reason: "no record of this copy".into(),
            });
        };
        match &copy.state {
            MailboxCopyState::Waiting { .. } => {}
            MailboxCopyState::SetAside { .. } => return answer(DeliverResponse::SetAside),
            MailboxCopyState::Delivered { .. } => return answer(DeliverResponse::Delivered),
            MailboxCopyState::Deleted { .. } => return answer(DeliverResponse::Deleted),
            MailboxCopyState::Lost { .. } => return answer(DeliverResponse::Lost),
            MailboxCopyState::Reserved { .. } => return later("not reported as accepted yet"),
            MailboxCopyState::Unknown => return later("last changed by a newer version"),
        }
        // Not by the project's name, nor by the domain, which may be another's by now.
        let Some(plane) = Self::plane_named_in(&txn, &t.mbx_id)? else {
            return later("the project's mail is off");
        };
        let (mailbox, _) = Self::find_mailbox_in(&txn, &t.mbx_id, |m| m.id == t.mailbox_id)?;
        // Deleted is fine: the account is there until the purge, and `undelete` brings it back.
        let Some(mailbox) = mailbox.filter(|m| m.state != MailboxState::Unknown) else {
            tracing::error!(mbx = %t.mbx_id, mailbox = %t.mailbox_id,
                "a copy waits for a mailbox that can't be read");
            return later("the mailbox can't be read");
        };
        let room = mailbox
            .quota_bytes
            .saturating_sub(mailbox.used_bytes)
            .saturating_sub(mailbox.queued_bytes);
        Ok(MailboxDelivery::Ready(Box::new(ReadyCopy {
            copy,
            mailbox,
            plane,
            room,
        })))
    }

    /// Whether the VM refuses the mailbox (§5.4): no change of it, so nothing becomes pending. A
    /// deleted one is refused by design, and isn't marked.
    fn set_refused_in(
        txn: &redb::WriteTransaction,
        t: &MailboxTarget,
        refused: bool,
    ) -> Result<()> {
        let mut rows = txn.open_table(MAILBOXES)?;
        let Some(mut m) = Self::mailbox_by_id_in(&rows, &t.mbx_id, &t.mailbox_id)? else {
            return Ok(());
        };
        if !m.known() || m.refused == refused || (refused && m.state == MailboxState::Deleted) {
            return Ok(());
        }
        m.refused = refused;
        Self::put_mailbox(&mut rows, &t.mbx_id, &m)
    }

    /// Whether the VM refused the mailbox at the last try of a copy that is still to be tried: the
    /// next one tells. A copy that fails otherwise says nothing of the mailbox, and may do so for
    /// good. One that can't be read may be such a one.
    pub(super) fn refused_copy_in(txn: &redb::WriteTransaction, t: &MailboxTarget) -> Result<bool> {
        let (lo, hi) = under(&format!("{}|w", of_mailbox(t)));
        for e in txn
            .open_table(MAIL_INBOUND)?
            .range(lo.as_str()..hi.as_str())?
        {
            let refused = decode::<MailboxCopy>(e?.1.value()).map_or(true, |c| match c.state {
                MailboxCopyState::Waiting { held } => {
                    held.is_some_and(|h| h.why == HeldWhy::Refused)
                }
                state => state == MailboxCopyState::Unknown,
            });
            if refused {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Change an accepted copy that isn't settled. `false`: there is none. `refused`: whether
    /// the VM said it doesn't know the mailbox, or showed that it does, which is noted with it.
    fn change_copy(
        &self,
        t: &MailboxTarget,
        in_id: &str,
        refused: Option<bool>,
        change: impl FnOnce(MailboxCopyState) -> MailboxCopyState,
    ) -> Result<bool> {
        let key = waiting_key(t, in_id);
        let txn = self.db.begin_write()?;
        {
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            let row = match rows.get(key.as_str())? {
                Some(v) => decode::<MailboxCopy>(v.value())?,
                None => return Ok(false),
            };
            if matches!(row.state, MailboxCopyState::Reserved { .. }) {
                return Ok(false);
            }
            let mut new = row.clone();
            if row.state != MailboxCopyState::Unknown {
                new.state = change(row.state.clone());
                if restarts(&row.state, &new.state) {
                    new.count = None;
                }
                if new == row && refused.is_none() {
                    return Ok(true);
                }
            }
            put_copy(&mut rows, &key, &new)?;
        }
        if let Some(refused) = refused {
            Self::set_refused_in(&txn, t, refused)?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// A try failed. One set aside meanwhile stays so. `false`: no such copy, or it is settled.
    /// After [`HeldWhy::Refused`] the mailbox takes no more at `RCPT` until the VM is seen to have it:
    /// `known`, as when it takes the mailbox and not the letter; or it had to say what the mailbox
    /// holds; or it took a letter; or, with no refused copy left to try, the reconciler has confirmed
    /// it ([`Store::mailbox_applied`]).
    pub fn hold_mailbox_copy(
        &self,
        t: &MailboxTarget,
        in_id: &str,
        why: HeldWhy,
        known: bool,
        now: u64,
    ) -> Result<bool> {
        let refused = match why {
            HeldWhy::Refused => Some(true),
            HeldWhy::NoRoom => Some(false),
            HeldWhy::Failed | HeldWhy::Unknown => known.then_some(false),
        };
        self.change_copy(t, in_id, refused, |state| match state {
            MailboxCopyState::Waiting { held } => {
                // Never ahead of the clock: one that was wrong would keep it from ever being old.
                let since = held.map_or(now, |h| h.since.min(now));
                MailboxCopyState::Waiting {
                    held: Some(Held { why, since }),
                }
            }
            other => other,
        })
    }

    /// Take a copy out of the queue: the edge hears it at its next try. `false` as above.
    pub fn set_mailbox_copy_aside(&self, t: &MailboxTarget, in_id: &str, now: u64) -> Result<bool> {
        self.change_copy(t, in_id, None, |state| match state {
            MailboxCopyState::Waiting { held } => MailboxCopyState::SetAside { since: now, held },
            other => other,
        })
    }

    /// Have a copy tried again as if for the first time. `false` as above.
    pub fn retry_mailbox_copy(&self, t: &MailboxTarget, in_id: &str) -> Result<bool> {
        self.change_copy(t, in_id, None, |_| MailboxCopyState::Waiting { held: None })
    }

    /// The end of a copy, once: a second one changes nothing and is `AlreadyDone`. `Unknown` if its
    /// mailbox was purged meanwhile.
    pub fn settle_mailbox_copy(
        &self,
        t: &MailboxTarget,
        in_id: &str,
        end: MailboxCopyEnd,
        now: u64,
    ) -> Result<InboundSettle> {
        let (from, to) = (waiting_key(t, in_id), settled_key(t, in_id));
        let (delivered, lost) = (
            end == MailboxCopyEnd::Delivered,
            end == MailboxCopyEnd::Lost,
        );
        let from_whom;
        let txn = self.db.begin_write()?;
        {
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            let row = rows
                .get(from.as_str())?
                .map(|v| decode::<MailboxCopy>(v.value()));
            let Some(mut copy) = row.transpose()? else {
                return Ok(match rows.get(to.as_str())? {
                    Some(_) => InboundSettle::AlreadyDone,
                    None => InboundSettle::Unknown,
                });
            };
            anyhow::ensure!(
                copy.state != MailboxCopyState::Unknown,
                "copy {in_id} is a newer version's"
            );
            copy.count = None;
            copy.state = match end {
                MailboxCopyEnd::Delivered => MailboxCopyState::Delivered { at: now },
                MailboxCopyEnd::Deleted { who } => MailboxCopyState::Deleted { at: now, who },
                MailboxCopyEnd::Lost => MailboxCopyState::Lost {
                    at: now,
                    nth: Some(Self::note_lost_in(&txn, &t.mbx_id)?),
                },
            };
            from_whom = copy.envelope_from.clone();
            rows.remove(from.as_str())?;
            put_copy(&mut rows, &to, &copy)?;
        }
        if delivered {
            Self::set_refused_in(&txn, t, false)?;
            Self::letter_taken_in(&txn, &t.mbx_id, now)?;
        }
        if lost {
            // Where the project's people look: nobody loses mail without being told.
            let (mailbox, _) = Self::find_mailbox_in(&*txn, &t.mbx_id, |m| m.id == t.mailbox_id)?;
            let mut e = entry(now, "system", MAIL_LOST);
            e.address = mailbox.map(|m| m.address).unwrap_or_default();
            e.detail = format!("{in_id} from <{from_whom}>");
            e.count = 1;
            Self::log_mailbox_change_in(&txn, &t.mbx_id, e)?;
        }
        txn.commit()?;
        Ok(InboundSettle::Applied)
    }

    /// The edge has lost the copy's message. If it was still to be delivered, one set aside too, that
    /// is its end, on record. Returns what the edge is told.
    pub fn lose_mailbox_copy(
        &self,
        t: &MailboxTarget,
        in_id: &str,
        now: u64,
    ) -> Result<DeliverResponse> {
        match self.mailbox_delivery(t, in_id)? {
            MailboxDelivery::Ready(_) | MailboxDelivery::Answer(DeliverResponse::SetAside) => {
                self.settle_mailbox_copy(t, in_id, MailboxCopyEnd::Lost, now)?;
                // Purged or settled meanwhile: the store knows which.
                Ok(match self.mailbox_delivery(t, in_id)? {
                    MailboxDelivery::Answer(answer) => answer,
                    MailboxDelivery::Ready(_) => DeliverResponse::retry("the copy has changed"),
                })
            }
            MailboxDelivery::Answer(answer) => Ok(answer),
        }
    }

    /// The message of a copy on record as lost is there after all: it is to be delivered again, and
    /// its owner no longer to be told that it is lost.
    /// `false`: it isn't on record as lost.
    pub fn found_mailbox_copy(&self, t: &MailboxTarget, in_id: &str) -> Result<bool> {
        let (to, from) = (waiting_key(t, in_id), settled_key(t, in_id));
        let txn = self.db.begin_write()?;
        {
            let mut rows = txn.open_table(MAIL_INBOUND)?;
            let row = rows
                .get(from.as_str())?
                .map(|v| decode::<MailboxCopy>(v.value()));
            let Some(mut copy) = row.transpose()? else {
                return Ok(false);
            };
            let MailboxCopyState::Lost { nth, .. } = copy.state else {
                return Ok(false);
            };
            if let Some(nth) = nth {
                Self::note_found_in(&txn, &t.mbx_id, nth)?;
            }
            copy.state = MailboxCopyState::Waiting { held: None };
            copy.past_since = None;
            copy.count = None;
            rows.remove(from.as_str())?;
            put_copy(&mut rows, &to, &copy)?;
        }
        txn.commit()?;
        Ok(true)
    }

    /// With the record of a purge, in its transaction: every copy and count of a plane, or of one
    /// of its mailboxes. How many of them were accepted letters that weren't settled.
    pub(super) fn drop_copies_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        mailbox_id: Option<&str>,
    ) -> Result<u64> {
        let whose = mailbox_id.map_or(mbx_id.to_string(), |m| format!("{mbx_id}|{m}"));
        let (lo, hi) = under(&whose);
        let mut waited = 0;
        txn.open_table(MAIL_INBOUND)?
            .retain_in(lo.as_str()..hi.as_str(), |k, v| {
                // One that can't be read may be a letter, and is counted as one.
                waited += u64::from(
                    k.split('|').nth(2) == Some("w")
                        && decode::<MailboxCopy>(v).map_or(true, |c| {
                            !matches!(c.state, MailboxCopyState::Reserved { .. })
                        }),
                );
                false
            })?;
        let mut daily = txn.open_table(MAIL_INBOUND_DAILY)?;
        daily.retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
        if mailbox_id.is_some() {
            let (lo, hi) = (format!("{whose}:"), format!("{whose};"));
            daily.retain_in(lo.as_str()..hi.as_str(), |_, _| false)?;
        }
        Ok(waited)
    }

    /// Part of [`Store::gc_mail_inbound`]: settled copies 30 days from then, reservations that were
    /// neither used nor given back, and what a build without these rows left behind of a purged
    /// mailbox. If the message of such a reservation was accepted after all, its report is recorded
    /// without it.
    pub(super) fn gc_mailbox_copies_in(txn: &redb::WriteTransaction, now: u64) -> Result<usize> {
        let mut rows = txn.open_table(MAIL_INBOUND)?;
        let mut stale = Vec::new();
        let mut changed = Vec::new();
        // The rows of one mailbox lie together.
        let mut last = (String::new(), false);
        for e in rows.range(ALL.0..ALL.1)? {
            let (k, v) = e?;
            let key = k.value();
            let mut ids = key.split('|');
            if let (Some(mbx), Some(mailbox)) = (ids.next(), ids.next()) {
                let whose = format!("{mbx}|{mailbox}");
                if last.0 != whose {
                    last = (whose, Self::mailbox_purged_in(txn, mbx, mailbox)?);
                }
                if last.1 {
                    stale.push(key.to_string());
                    continue;
                }
            }
            let mut copy = match decode::<MailboxCopy>(v.value()) {
                Ok(c) => c,
                Err(e) => {
                    unreadable_row("mailbox copy", key, &e);
                    continue;
                }
            };
            let past = copy.past_since;
            match &mut copy.state {
                MailboxCopyState::Reserved { .. } => {
                    // Either way: one from a clock that was ahead would take up room for as long.
                    if now.abs_diff(copy.created_unix) > RESERVATION_TTL_SECS {
                        stale.push(key.to_string());
                    }
                }
                MailboxCopyState::Delivered { at }
                | MailboxCopyState::Deleted { at, .. }
                | MailboxCopyState::Lost { at, .. } => {
                    let over = now.saturating_sub(*at) > INBOUND_RETENTION_SECS;
                    let early = *at > now.saturating_add(CLOCK_SLACK_SECS);
                    if early {
                        // Settled by a clock that was ahead: the 30 days are from now.
                        *at = now;
                    }
                    copy.past_since = match past {
                        Some(p) if over && p <= now => Some(p),
                        _ => over.then_some(now),
                    };
                    if copy.past_since.is_some_and(|p| now - p >= PAST_FOR_SECS) {
                        stale.push(key.to_string());
                    } else if early || copy.past_since != past {
                        changed.push((key.to_string(), copy));
                    }
                }
                MailboxCopyState::Waiting { .. }
                | MailboxCopyState::SetAside { .. }
                | MailboxCopyState::Unknown => {}
            }
        }
        for k in &stale {
            rows.remove(k.as_str())?;
        }
        for (k, copy) in changed {
            put_copy(&mut rows, &k, &copy)?;
        }
        Ok(stale.len())
    }
}
