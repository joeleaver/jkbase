//! Keep a running Firecracker from its guest's block I/O for a moment, so that it answers requests.
//!
//! It does that I/O on the thread that answers, up to a queue's 256 requests in a row (v1.15.1,
//! `VirtioBlock::process_queue`). A rate limiter stops it before the next request, on every drive: the
//! root's reads wait for the same disk as the data's. Nothing is lost: what is held stays in its queue. When
//! the limiter goes, its timer, armed by the first request held, has the queue done within 100 ms.
//!
//! **In a pause none of it is done,** however long ago the hold was lifted and by whom. Firecracker's API
//! adapter keeps the event loop to itself from a pause until the resume (`ApiServerAdapter::process`), and
//! timer and queue are served only from that loop. So a paused VM can change its drive with requests
//! held: they go to the drive it resumes on, or into the snapshot, and to the drive it wakes on. The
//! on-box test `what_is_held_waits_for_the_end_of_a_pause` asks the Firecracker that the tests name: name the
//! new one there, and run it, before another is taken.
//!
//! A new limiter lets one request per drive pass, as its bucket begins full: whoever needs a quiet VMM
//! gives the guest a moment to use it up.
//!
//! **A hold must be lifted.** A snapshot would keep it, so a jailed VM's lifts it first.
//!
//! Each call blocks for up to `wait` per request.

use crate::pause::{Api, once};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::time::Duration;

/// Far more than a VM of ours has. What answers may be the attacker's.
const MAX_DRIVES: usize = 64;
/// One request in an hour: none, for as long as a hold may last.
const HOUR_MS: u64 = 3_600_000;

/// The VM's drives, and whether each has a limiter. None of ours has one but for a hold.
fn drives(api: &Api, wait: Duration) -> Result<Vec<(String, bool)>> {
    let config: Value = serde_json::from_str(&once(api, "GET", "/vm/config", "", wait)?)?;
    let drives = config["drives"].as_array().context("no drives")?;
    ensure!(drives.len() <= MAX_DRIVES, "{} drives", drives.len());
    let one = |d: &Value| {
        let id = d["drive_id"].as_str().context("a drive without an id")?;
        // It goes into a request's path.
        let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        ensure!(!id.is_empty() && id.bytes().all(plain), "drive {id:?}");
        Ok((id.to_string(), !d["rate_limiter"].is_null()))
    };
    drives.iter().map(one).collect()
}

fn limit(api: &Api, id: &str, (size, refill): (u64, u64), wait: Duration) -> Result<()> {
    let ops = json!({"size": size, "refill_time": refill});
    let body = json!({"drive_id": id, "rate_limiter": {"ops": ops}}).to_string();
    once(api, "PATCH", &format!("/drives/{id}"), &body, wait).map(drop)
}

/// After an error some drives may be held, or be so later: [`lift`] is due all the same.
pub fn hold(api: &Api, wait: Duration) -> Result<()> {
    for (id, _) in drives(api, wait)? {
        limit(api, &id, (1, HOUR_MS), wait).with_context(|| format!("hold drive {id}"))?;
    }
    Ok(())
}

/// Lift what any server held. Firecracker takes connections in the order they came, so a hold that was
/// never answered is done, and seen here, before this asks. Whether there was one.
pub fn lift(api: &Api, wait: Duration) -> Result<bool> {
    let mut any = false;
    for (id, held) in drives(api, wait)? {
        if held {
            // A size of 0 is no limiter.
            limit(api, &id, (0, 0), wait).with_context(|| format!("let go of drive {id}"))?;
            any = true;
        }
    }
    Ok(any)
}
