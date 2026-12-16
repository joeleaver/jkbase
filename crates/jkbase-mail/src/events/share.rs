//! How the poller shares its hand between projects: what each held message is keyed by, the
//! order the held are retried in, whether our side as a whole looks down, and what is parked when
//! the hand is over [`HELD_MAX`](super::HELD_MAX). The poller's module doc says why.
//!
//! An event's *share key* is its SES tenant (`mail.tags["ses:tenant"]`, one per project), or, if
//! SES gave none, its configuration set. It decides fairness only, never attribution, which is
//! the server's alone (by provider message id, P0-MAIL-9). A tenant can't choose it: the edge
//! names both by API parameter from the server's authorization, strips every `X-SES-*` header and
//! passes no tags of its own, and SES reserves the `ses:` prefix.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use tokio::time::Instant;

use super::QueueMessage;

/// What a held message is shared by. `None`: its envelope couldn't be verified (a signing-cert
/// fetch failed or hung), which is our side for everyone, not one project. `Some("")`: verified,
/// but SES named no tenant or configuration set (its older notification format).
pub(super) type Key = Option<String>;

/// SES's names are at most 64 characters; anything else isn't one, and shares the unnamed key.
const MAX_KEY: usize = 64;

/// The share key of a verified SES `Message` (see the module doc).
pub(super) fn share_key(message: &str) -> String {
    let v: Option<Value> = serde_json::from_str(message).ok();
    let tags = v.as_ref().and_then(|v| v.get("mail")?.get("tags"));
    ["ses:tenant", "ses:configuration-set"]
        .iter()
        .find_map(|t| tags?.get(t)?.get(0)?.as_str())
        .filter(|k| k.len() <= MAX_KEY && k.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or("")
        .to_owned()
}

/// A message in hand.
pub(super) struct Held {
    pub msg: QueueMessage,
    /// When this receive was taken: the hold ends [`HOLD_MAX`](super::HOLD_MAX) after.
    pub since: Instant,
    /// When its visibility was last set.
    pub hidden: Instant,
    /// Not tried again before this.
    pub not_before: Instant,
    /// How many times the server matched it to no send.
    pub unmatched: u32,
    /// Its share key, from its last handling (`None` before the first, too).
    pub key: Key,
    /// When it last failed for our own reasons; cleared when the server answers it.
    pub failed_at: Option<Instant>,
    /// How many times it failed for our own reasons in this hold.
    pub failures: u32,
}

/// What in hand is due by `now`, round-robin by key: one of each key in turn, keys ordered by
/// their longest-due message, each key's own longest-due first (due: its last try plus its wait). So a chunk holds up
/// to [`CHUNK`](super::CHUNK) projects, and however many one project has stuck, another's held
/// event is in the first chunk that reaches its key.
pub(super) fn round_robin(held: &HashMap<String, Held>, now: Instant) -> Vec<String> {
    let mut by_key: BTreeMap<&Key, Vec<(Instant, &String)>> = BTreeMap::new();
    for (id, h) in held.iter().filter(|(_, h)| h.not_before <= now) {
        by_key.entry(&h.key).or_default().push((h.not_before, id));
    }
    let mut queues: Vec<Vec<(Instant, &String)>> = by_key
        .into_values()
        .map(|mut q| {
            // Latest first, so popping yields the least recently tried.
            q.sort_by(|a, b| b.cmp(a));
            q
        })
        .collect();
    queues.sort_by_key(|q| q.last().map(|(t, _)| *t));
    let mut out = Vec::new();
    while !queues.is_empty() {
        queues.retain_mut(|q| match q.pop() {
            Some((_, id)) => {
                out.push(id.clone());
                true
            }
            None => false,
        });
    }
    out
}

/// Whether our side looks down for everyone, not for one project: since the server last answered
/// any event, events of two or more keys failed, or one couldn't even be verified (the signing
/// cert's host, which no health check covers). One key's failures alone prove nothing about the
/// rest, so they never stop the receive; nor do several keys' failures once the server has
/// answered a health check after them (`server_up`): then it is up, and those projects' events
/// are what fails.
pub(super) fn looks_down(
    held: &HashMap<String, Held>,
    last_answer: Option<Instant>,
    server_up: Option<Instant>,
) -> bool {
    let up = last_answer.max(server_up);
    let mut seen: Option<&String> = None;
    for h in held.values() {
        let Some(f) = h.failed_at else { continue };
        match (&h.key, seen) {
            (None, _) if last_answer.is_some_and(|a| f <= a) => {}
            (None, _) => return true,
            _ if up.is_some_and(|a| f <= a) => {}
            (Some(k), None) => seen = Some(k),
            (Some(k), Some(s)) if k != s => return true,
            _ => {}
        }
    }
    false
}

/// What to park so at most `max` stay in hand: repeatedly the key with the most in hand gives up
/// its message that failed most (oldest first), so the largest share shrinks to everyone else's
/// and a key below it is never touched. What fails for our reasons goes first; only if that isn't
/// enough does what waits on an unmatched grace (done within minutes anyway).
pub(super) fn over_share(held: &HashMap<String, Held>, max: usize) -> Vec<String> {
    let excess = held.len().saturating_sub(max);
    let mut out = Vec::with_capacity(excess);
    for failing in [true, false] {
        if out.len() >= excess {
            break;
        }
        let mut by_key: BTreeMap<&Key, Vec<(&String, &Held)>> = BTreeMap::new();
        for (id, h) in held
            .iter()
            .filter(|(_, h)| h.failed_at.is_some() == failing)
        {
            by_key.entry(&h.key).or_default().push((id, h));
        }
        for q in by_key.values_mut() {
            // Worst last: most failures, then oldest hold.
            q.sort_by_key(|(_, h)| (h.failures, Reverse(h.since)));
        }
        while out.len() < excess {
            let Some(q) = by_key.values_mut().max_by_key(|q| q.len()) else {
                break;
            };
            match q.pop() {
                Some((id, _)) => out.push(id.clone()),
                None => break,
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn held(key: Option<&str>, failed: Option<Instant>, failures: u32, t: Instant) -> Held {
        Held {
            msg: QueueMessage {
                id: String::new(),
                receipt: String::new(),
                body: String::new(),
                receive_count: 1,
            },
            since: t,
            hidden: t,
            not_before: t,
            unmatched: 0,
            key: key.map(str::to_owned),
            failed_at: failed,
            failures,
        }
    }

    #[test]
    fn share_key_reads_tenant_then_configuration_set() {
        let m = |tags: &str| format!(r#"{{"mail":{{"tags":{tags}}}}}"#);
        let both = m(r#"{"ses:tenant":["prj-a"],"ses:configuration-set":["prj-a-tx"]}"#);
        assert_eq!(share_key(&both), "prj-a");
        assert_eq!(
            share_key(&m(r#"{"ses:configuration-set":["prj-b-tx"]}"#)),
            "prj-b-tx"
        );
        assert_eq!(share_key(&m(r#"{"project":["victim"]}"#)), "");
        assert_eq!(
            share_key(&m(&format!(r#"{{"ses:tenant":["{}"]}}"#, "x".repeat(65)))),
            ""
        );
        assert_eq!(share_key("not json"), "");
    }

    #[test]
    fn retries_interleave_keys() {
        let t = Instant::now();
        let mut h = HashMap::new();
        for i in 0..5u64 {
            let mut a = held(Some("a"), None, 0, t);
            a.not_before = t - Duration::from_secs(100 - i);
            h.insert(format!("a{i}"), a);
        }
        let mut b = held(Some("b"), None, 0, t);
        b.not_before = t - Duration::from_secs(1);
        h.insert("b0".into(), b);
        let mut later = held(Some("c"), None, 0, t);
        later.not_before = t + Duration::from_secs(1);
        h.insert("c0".into(), later);
        assert_eq!(round_robin(&h, t), ["a0", "b0", "a1", "a2", "a3", "a4"]);
    }

    #[test]
    fn down_needs_two_keys_or_an_unverified_failure() {
        let t = Instant::now();
        let s = Duration::from_secs;
        let mut h = HashMap::new();
        h.insert("a".into(), held(Some("a"), Some(t), 1, t));
        h.insert("a2".into(), held(Some("a"), Some(t), 1, t));
        assert!(!looks_down(&h, None, None));
        h.insert("b".into(), held(Some("b"), Some(t - s(5)), 1, t));
        assert!(looks_down(&h, None, None));
        // b failed before the last answer, a with it (same chunk): only a since.
        assert!(!looks_down(&h, Some(t - s(1)), None));
        assert!(!looks_down(&h, Some(t), None));
        // The server answered a health check after both failed: up, so a and b are what fail.
        assert!(!looks_down(&h, None, Some(t)));
        assert!(looks_down(&h, None, Some(t - s(6))));
        h.insert("u".into(), held(None, Some(t), 1, t));
        assert!(looks_down(&h, Some(t - s(1)), None));
        // A health check says nothing about the signing cert's host.
        assert!(looks_down(&h, None, Some(t)));
    }

    #[test]
    fn the_largest_share_is_parked_first() {
        let t = Instant::now();
        let mut h = HashMap::new();
        for i in 0..6 {
            h.insert(format!("a{i}"), held(Some("a"), Some(t), i, t));
        }
        h.insert("b".into(), held(Some("b"), Some(t), 99, t));
        h.insert("w".into(), held(Some("w"), None, 0, t));
        let mut p = over_share(&h, 4);
        p.sort();
        assert_eq!(p, ["a2", "a3", "a4", "a5"]);
        // Past what fails, the waiting go too, the largest key first.
        assert_eq!(over_share(&h, 0).len(), 8);
        assert!(over_share(&h, 8).is_empty());
    }
}
