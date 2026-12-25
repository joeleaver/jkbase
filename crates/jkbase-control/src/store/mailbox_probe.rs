//! Managed mailboxes: whether a project's mail VM takes mail at all, told by the host's own probe
//! (docs/managed-mailboxes-design.md §5.4). After an hour without a sign of it the plane is *shut*:
//! its mailboxes take no more at `RCPT`, so that the sender's server holds the mail and in the end
//! tells the sender, which we never may.
//!
//! **Only the probe can shut a project**, and only by hearing nothing, "later" or a no to all mail. What becomes of a
//! customer's letter can open it, never shut it: one bad message would speak for everybody.
//!
//! The hour is counted, not taken from two clocks: a server that was down for a day, or a clock that
//! leapt, has not listened to the VM meanwhile.

use super::mail_domains::decode;
use super::mailbox_plane::{entry, under};
use super::*;

/// Between two probes of a VM.
pub const PROBE_EVERY_SECS: u64 = 300;
/// This much silence shuts the project.
pub const SHUT_AFTER_SECS: u64 = 3600;
/// The most that lies between two probes that follow each other. A longer gap counts as this.
const GAP_MOST_SECS: u64 = 2 * PROBE_EVERY_SECS;

/// Probes in a row without a good or a refused one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Silent {
    /// The last of them.
    pub at: u64,
    /// How long it has gone on.
    pub secs: u64,
}

/// How a probe went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probed {
    /// The VM took it.
    Good,
    /// It takes mail and refuses the probe's mailbox: that one's trouble, nobody else's.
    Refused,
    /// No answer, "later", or a no before it was told whom the letter is for.
    Silent,
}

/// What a probe changed for the project's mail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    AsBefore,
    Shut,
    Opened,
}

impl Store {
    /// Whether a probe has something to tell: a letter waits after a failed try, or an earlier
    /// probe heard nothing. A letter without room, or for a deleted mailbox, waits for its owner and
    /// not for the VM, which may sleep on.
    pub fn wants_probe(&self, plane: &MailboxPlane) -> Result<bool> {
        if plane.state != PlaneState::On {
            return Ok(false);
        }
        if plane.shut || plane.silent.is_some() {
            return Ok(true);
        }
        let txn = self.db.begin_read()?;
        let copies = txn.open_table(MAIL_INBOUND)?;
        let (lo, hi) = under(&plane.mbx_id);
        for e in txn.open_table(MAILBOXES)?.range(lo.as_str()..hi.as_str())? {
            let Ok(m) = decode::<Mailbox>(e?.1.value()) else {
                continue; // told of wherever its mail is
            };
            if m.state == MailboxState::Deleted {
                continue;
            }
            let (lo, hi) = under(&format!("{}|{}|w", plane.mbx_id, m.id));
            for e in copies.range(lo.as_str()..hi.as_str())? {
                let waits = decode::<MailboxCopy>(e?.1.value()).is_ok_and(|c| {
                    matches!(c.state, MailboxCopyState::Waiting { held: Some(h) }
                        if h.why != HeldWhy::NoRoom)
                });
                if waits {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Write down how a probe of `plane` went. Nothing, if it was stopped or started again since.
    pub fn note_probe(&self, plane: &MailboxPlane, went: Probed, now: u64) -> Result<Gate> {
        let txn = self.db.begin_write()?;
        let found = Self::plane_by_id_in(&*txn, &plane.mbx_id)?;
        let same = |p: &MailboxPlane| p.state == PlaneState::On && p.state_seq == plane.state_seq;
        let Some(mut p) = found.filter(same) else {
            return Ok(Gate::AsBefore);
        };
        if went != Probed::Silent {
            let gate = Self::heard_from_in(&txn, p, now)?;
            txn.commit()?;
            return Ok(gate);
        }
        let silent = p.silent.map_or(Silent { at: now, secs: 0 }, |s| Silent {
            at: now,
            secs: s
                .secs
                .saturating_add(now.saturating_sub(s.at).min(GAP_MOST_SECS)),
        });
        p.silent = Some(silent);
        let shuts = !p.shut && silent.secs >= SHUT_AFTER_SECS;
        if shuts {
            p.shut = true;
            Self::log_mailbox_change_in(&txn, &p.mbx_id, entry(now, "system", "shut"))?;
        }
        Self::put_plane_in(&txn, &p)?;
        txn.commit()?;
        Ok(if shuts { Gate::Shut } else { Gate::AsBefore })
    }

    /// The VM took a customer's letter: as good as a probe.
    pub(super) fn letter_taken_in(
        txn: &redb::WriteTransaction,
        mbx_id: &str,
        now: u64,
    ) -> Result<Gate> {
        match Self::plane_by_id_in(txn, mbx_id)? {
            Some(p) => Self::heard_from_in(txn, p, now),
            None => Ok(Gate::AsBefore),
        }
    }

    fn heard_from_in(txn: &redb::WriteTransaction, mut p: MailboxPlane, now: u64) -> Result<Gate> {
        let was_shut = std::mem::take(&mut p.shut);
        if p.silent.take().is_some() || was_shut {
            Self::put_plane_in(txn, &p)?;
        }
        if was_shut {
            Self::log_mailbox_change_in(txn, &p.mbx_id, entry(now, "system", "opened"))?;
        }
        Ok(if was_shut {
            Gate::Opened
        } else {
            Gate::AsBefore
        })
    }
}
