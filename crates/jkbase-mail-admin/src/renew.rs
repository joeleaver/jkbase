//! Time for the letters that waited out a restore's hold (docs/managed-mailboxes-design.md §7).
//! Stalwart gives a letter up by the date it was written on, and the copy's age and the hold both
//! count: one for a mailbox of ours could be past its end before the released server has tried it once,
//! and its writer would hear that it failed.

use crate::client::{Client, Dial, Error, broken};
use crate::ops::{Kind, Op};
use crate::queue::{BATCH, Inside, PAUSE, ROUNDS, Waits, in_time, path};
use crate::reconcile::Wanted;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

/// What a letter to one of ours has left at least when sending begins again: as long as one to
/// outside gets from the start.
const LEFT: Duration = Duration::days(3);

/// Give every letter that waits for a mailbox of the project three days from `now`, unless it has
/// longer. For the end of the hold, after [`crate::cancel_outside`] and while sending is still held.
/// Parked recipients stay as they are. How many letters were changed; `Ok` only once a look
/// at the whole queue found none left. May be cut off anywhere and called again.
pub async fn renew_inside<D: Dial>(
    client: &Client<D>,
    wanted: &[Wanted],
    now: DateTime<Utc>,
) -> Result<usize, Error> {
    in_time(run(client, &Inside::new(wanted), now + LEFT)).await
}

async fn run<D: Dial>(
    client: &Client<D>,
    inside: &Inside,
    until: DateTime<Utc>,
) -> Result<usize, Error> {
    // As it is written: whole seconds.
    let said = until.to_rfc3339_opts(SecondsFormat::Secs, true);
    let end = json!({"@type": "Ttl", "expiresAt": said});
    let mut changed = 0;
    for _ in 0..ROUNDS {
        let (mut found, mut refused) = (false, false);
        for ids in client.ids(Kind::Waiting).await?.chunks(BATCH) {
            let letters = client.get::<Waits>(Kind::Waiting, ids).await?;
            let changes: Map<String, Value> = letters
                .iter()
                .filter_map(|l| Some((l.id.clone(), renewed(l, inside, until, &end)?)))
                .collect();
            if changes.is_empty() {
                continue;
            }
            found = true;
            let n = changes.len();
            // The next look says whether it did.
            match client.call(Op::ChangeWaiting(changes)).await {
                Err(Error::Refused(_)) => refused = true,
                said => {
                    said?;
                    changed += n;
                }
            }
        }
        if !found {
            return Ok(changed);
        }
        if refused {
            tokio::time::sleep(PAUSE).await;
        }
    }
    Err(broken("letters to our own mailboxes still run out"))
}

/// The change to one letter, if it needs any.
fn renewed(letter: &Waits, inside: &Inside, until: DateTime<Utc>, end: &Value) -> Option<Value> {
    let soon = |at: DateTime<Utc>| at.timestamp() < until.timestamp();
    let mut patch = Map::new();
    for (address, r) in &letter.recipients {
        // One that is given up by the number of tries isn't by the hold.
        if r.is_pending() && !r.is_parked() && inside.has(address) && r.expires().is_some_and(soon)
        {
            patch.insert(format!("{}/expires", path(address)), end.clone());
        }
    }
    (!patch.is_empty()).then(|| patch.into())
}
