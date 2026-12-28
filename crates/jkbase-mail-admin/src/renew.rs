//! Time for the letters that waited out a restore's hold (docs/managed-mailboxes-design.md §7).
//! Stalwart goes by the date a letter was written on, and the copy's age and the hold both count: one
//! for a mailbox of ours could be past its end before the released server has tried it once, and its
//! writer would hear that it failed. One older than a day is reported as late **before** it is tried,
//! so that date moves too.

use crate::client::{Client, Dial, Error};
use crate::queue::{
    ADDRESS_COST, AllMailboxes, Change, LETTER_COST, PATIENCE, Run, Waits, Whom, date, in_time,
    path,
};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};

/// What a letter to one of ours has left at least when sending begins again: as long as one to
/// outside gets from the start.
const LEFT: Duration = Duration::days(3);

/// Give every letter that waits for a mailbox of the project three days from `now`, unless it has
/// longer, and no notice that it is late before then. For the end of the hold, after
/// [`crate::cancel_outside`] and while sending is still held. Parked recipients have longer. How
/// many letters were changed; `Ok` only once a look at the whole queue found none left. May be cut off
/// anywhere and called again.
///
/// **Both belong right before the end of the hold, again if they ran earlier.** Only the queue is held:
/// the server's own tasks run, and an invitation among them queues a letter to outside, from the copy's
/// time, after the cancelling.
pub async fn renew_inside<D: Dial>(
    client: &Client<D>,
    mailboxes: &AllMailboxes,
    now: DateTime<Utc>,
) -> Result<usize, Error> {
    let until = now + LEFT;
    let nothing = |_| std::future::ready(Ok(()));
    let mut run = Run::new(client, Whom::Ours(mailboxes, until), nothing);
    // A letter that has less is due before then, and one changed isn't by those dates: so what is
    // renewed, and what is parked, is behind the last look.
    let work = run.until_done(until.timestamp() - 1);
    Ok(in_time(PATIENCE, work).await?.letters)
}

/// The change to one letter.
pub(crate) struct Renewal {
    id: String,
    patch: Value,
    cost: usize,
}

impl Change for Renewal {
    fn id(&self) -> &str {
        &self.id
    }

    fn wire(&self, _: &Whom) -> Value {
        self.patch.clone()
    }
}

impl Renewal {
    /// If it needs any.
    pub fn of(letter: Waits, inside: &AllMailboxes, until: DateTime<Utc>) -> Option<Self> {
        let soon = |at: DateTime<Utc>| at.timestamp() < until.timestamp();
        let said = date(until.timestamp());
        let mut patch = Map::new();
        for (address, r) in &letter.recipients {
            if !r.is_pending() || !inside.has(address) {
                continue;
            }
            // One that is given up by the number of tries isn't by the hold.
            if r.expires().is_some_and(soon) {
                let end = json!({"@type": "Ttl", "expiresAt": said});
                patch.insert(format!("{}/expires", path(address)), end);
            }
            // "Never again" is told as a date before 1970, or as "1970-01-01T00:00:255Z", which is none.
            if r.notifies()
                .is_some_and(|at| soon(at) && at.timestamp() >= 0)
            {
                patch.insert(format!("{}/notifyDue", path(address)), said.clone().into());
            }
        }
        let cost = patch.keys().map(|at| at.len() + 2 * ADDRESS_COST);
        let cost = LETTER_COST + letter.id.len() + cost.sum::<usize>();
        (!patch.is_empty()).then(|| Self {
            id: letter.id,
            patch: patch.into(),
            cost,
        })
    }

    /// About what it takes in memory.
    pub fn cost(&self) -> usize {
        self.cost
    }
}
