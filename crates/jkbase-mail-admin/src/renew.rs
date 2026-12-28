//! Time for the letters that waited out a restore's hold (docs/managed-mailboxes-design.md §7).
//! Stalwart goes by the date a letter was written on, and the copy's age and the hold both count: one
//! for a mailbox of ours could be past its end before the released server has tried it once, and its
//! writer would hear that it failed. One older than a day is reported as late **before** it is tried,
//! so that date moves too.

use crate::client::{Client, Dial, Error, broken};
use crate::ops::{Kind, Op};
use crate::queue::{
    AGAIN, AllMailboxes, BATCH, MAX_LOOKS, MAX_TO, PATIENCE, PAUSE, Waits, in_time, path,
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

/// What a letter to one of ours has left at least when sending begins again: as long as one to
/// outside gets from the start.
const LEFT: Duration = Duration::days(3);

/// Give every letter that waits for a mailbox of the project three days from `now`, unless it has
/// longer, and no notice that it is late before then. For the end of the hold, after
/// [`crate::cancel_outside`] and while sending is still held. Parked recipients stay as they are. How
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
    in_time(PATIENCE, run(client, mailboxes, now + LEFT)).await
}

/// A page at a time, as the cancelling does. A changed letter goes to its new place in the order and
/// those behind it move up, so the same place is looked at until there is nothing to do, and all of it
/// once more after a pass that changed any.
async fn run<D: Dial>(
    client: &Client<D>,
    inside: &AllMailboxes,
    until: DateTime<Utc>,
) -> Result<usize, Error> {
    let (mut from, mut changed, mut done) = (0, false, 0);
    // The letters changed by the last look, and how often some of them came again.
    let (mut last, mut again) = (BTreeSet::new(), 0);
    for _ in 0..MAX_LOOKS {
        let page = client.waiting(from, false).await?;
        if page.is_empty() {
            if !changed {
                return Ok(done);
            }
            (from, changed) = (0, false);
            continue;
        }
        let mut changes = Vec::new();
        for ids in page.chunks(BATCH) {
            for letter in client.get::<Waits>(Kind::Waiting, ids).await? {
                if letter.recipients.len() > MAX_TO {
                    return Err(broken("a letter to more than may be"));
                }
                if let Some(change) = renewed(&letter, inside, until) {
                    changes.push((letter.id, change));
                }
            }
        }
        if changes.is_empty() {
            from += page.len();
            continue;
        }
        changed = true;
        let ids: BTreeSet<String> = changes.iter().map(|(id, _)| id.clone()).collect();
        // "Done" isn't believed.
        again = match ids.is_disjoint(&last) {
            true => 0,
            false => again + 1,
        };
        if again == AGAIN {
            return Err(broken("letters to our own mailboxes still run out"));
        }
        if again > 0 {
            tokio::time::sleep(PAUSE).await;
        }
        done += ids.difference(&last).count();
        for some in changes.chunks(BATCH) {
            match client
                .call(Op::ChangeWaiting(some.iter().cloned().collect()))
                .await
            {
                // One of them; the next look says which.
                Err(Error::Refused(_)) => {}
                said => drop(said?),
            }
        }
        last = ids;
    }
    Err(broken("the queue has no end"))
}

/// The change to one letter, if it needs any.
fn renewed(letter: &Waits, inside: &AllMailboxes, until: DateTime<Utc>) -> Option<Value> {
    let soon = |at: DateTime<Utc>| at.timestamp() < until.timestamp();
    // As it is written: whole seconds.
    let said = until.to_rfc3339_opts(SecondsFormat::Secs, true);
    let mut patch = Map::new();
    for (address, r) in &letter.recipients {
        if !r.is_pending() || r.is_parked() || !inside.has(address) {
            continue;
        }
        // One that is given up by the number of tries isn't by the hold.
        if r.expires().is_some_and(soon) {
            let end = json!({"@type": "Ttl", "expiresAt": said});
            patch.insert(format!("{}/expires", path(address)), end);
        }
        // Before 1970 is how the program writes "never again".
        if r.notifies()
            .is_some_and(|at| soon(at) && at.timestamp() >= 0)
        {
            patch.insert(format!("{}/notifyDue", path(address)), said.clone().into());
        }
    }
    (!patch.is_empty()).then(|| patch.into())
}
