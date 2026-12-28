//! A queue of any length and mixture comes to its end (`crate::queue`), at a cost that grows with it.

use super::answers::{result, says};
use super::queue::{ALICE, FRIEND, NOW, all};
use crate::fake::queue::letter;
use crate::queue::PARKED;
use crate::*;
use chrono::DateTime;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// Whose letter it is, and when it is due.
#[derive(Clone, Copy)]
struct Mix(fn(usize) -> (Whose, i64));

#[derive(Clone, Copy, PartialEq)]
enum Whose {
    Ours,
    Outside,
    Both,
}

/// A queue by the VM's rules, quick enough for very many letters.
struct Long {
    mix: Mix,
    /// By date and letter; one of [`Whose::Both`] gets its second place when it is parked.
    index: BTreeSet<(i64, usize)>,
    cancelled: BTreeSet<usize>,
    /// The cancelling is over.
    renewing: bool,
    renewed: BTreeSet<usize>,
    calls: usize,
}

/// The renewal's three days from here.
const AFTER: i64 = 1_798_000_000;
const UNTIL: i64 = AFTER + 3 * 86_400;

fn unix(at: &Value) -> Option<i64> {
    let at = DateTime::parse_from_rfc3339(at.as_str()?).unwrap();
    Some(at.timestamp())
}

impl Long {
    fn letter(&self, id: &str) -> Option<Value> {
        let n = id.parse().unwrap();
        let (whose, due) = self.mix.0(n);
        let cancelled = self.cancelled.contains(&n);
        let to: &[&str] = match whose {
            Whose::Ours => &[ALICE],
            Whose::Outside if cancelled => return None,
            Whose::Outside => &[FRIEND],
            Whose::Both => &[ALICE, FRIEND],
        };
        let mut l = letter(id, ALICE, to);
        for address in to {
            let r = &mut l["recipients"][*address];
            r["retryDue"] = DateTime::from_timestamp(due, 0)
                .unwrap()
                .to_rfc3339()
                .into();
            r["notifyDue"] = r["retryDue"].clone();
        }
        if self.renewed.contains(&n) {
            let r = &mut l["recipients"][ALICE];
            let until = DateTime::from_timestamp(UNTIL, 0).unwrap().to_rfc3339();
            r["notifyDue"] = until.clone().into();
            r["expires"]["expiresAt"] = until.into();
        }
        if cancelled {
            // As it was told to.
            let parked = |more: u64| {
                let at = DateTime::from_timestamp(7_258_118_400 + more as i64, 0).unwrap();
                at.to_rfc3339()
            };
            let r = &mut l["recipients"][FRIEND];
            r["retryDue"] = parked(NOW / 1_000_000).into();
            r["notifyDue"] = parked(NOW % 1_000_000).into();
            r["expires"]["expiresAt"] = PARKED.into();
        }
        Some(l)
    }

    fn answer(&mut self, method: &str, a: &Value) -> Value {
        self.calls += 1;
        match method {
            "x:QueuedMessage/query" => {
                let due = &a["filter"];
                let from = unix(&due["dueIsGreaterThanOrEqual"]).unwrap();
                let to = unix(&due["dueIsLessThanOrEqual"]).unwrap_or(i64::MAX);
                let number = |name: &str| a[name].as_u64().unwrap() as usize;
                let mut seen = BTreeSet::new();
                let found = self.index.range((from, 0)..=(to, usize::MAX));
                let found = found.map(|(_, n)| *n).filter(|n| seen.insert(*n));
                let page = found.skip(number("position")).take(number("limit"));
                json!({"ids": page.map(|n| n.to_string()).collect::<Vec<_>>()})
            }
            "x:QueuedMessage/get" => {
                let ids = a["ids"].as_array().unwrap().iter();
                let list = ids.filter_map(|id| self.letter(id.as_str().unwrap()));
                json!({"list": list.collect::<Vec<_>>()})
            }
            _ if self.renewing => {
                for (id, patch) in a["update"].as_object().unwrap() {
                    let n = id.parse().unwrap();
                    let changed: Vec<_> = patch.as_object().unwrap().keys().collect();
                    let ours = ["expires", "notifyDue"].map(|f| format!("recipients/{ALICE}/{f}"));
                    assert!(changed.iter().all(|at| ours.contains(at)), "{changed:?}");
                    assert_eq!(changed.len(), 2);
                    assert!(self.renewed.insert(n), "{n} twice");
                    // It is due by the next try still.
                    assert!(self.index.contains(&(self.mix.0(n).1, n)));
                }
                json!({"updated": a["update"]})
            }
            _ => {
                for id in a["update"].as_object().unwrap().keys() {
                    let n = id.parse().unwrap();
                    let (whose, due) = self.mix.0(n);
                    assert!(self.cancelled.insert(n), "{n} twice");
                    match whose {
                        Whose::Ours => panic!("{n} is ours"),
                        Whose::Outside => assert!(self.index.remove(&(due, n))),
                        Whose::Both => assert!(self.index.insert((7_258_118_400, n))),
                    }
                }
                json!({"updated": a["update"]})
            }
        }
    }
}

/// `clear_parked` on a living queue longer than one answer tells: it's read by shorter spans.
#[tokio::test]
async fn a_long_queue_with_nobody_parked_is_said_to_be_so() {
    let letters = 12_000;
    let mix = Mix(|n| (Whose::Ours, 1_796_083_200 + n as i64 / 7));
    let long = Mutex::new(Long {
        mix,
        index: (0..letters).map(|n| (mix.0(n).1, n)).collect(),
        cancelled: BTreeSet::new(),
        renewing: false,
        renewed: BTreeSet::new(),
        calls: 0,
    });
    let client = says(move |m, a| result(m, long.lock().unwrap().answer(m, a)));
    assert_eq!(clear_parked(&client).await.unwrap(), 0);
}

/// The calls the cancelling took, and the renewal after it.
async fn both(letters: usize, mix: Mix) -> (usize, usize) {
    let long = Arc::new(Mutex::new(Long {
        mix,
        index: (0..letters).map(|n| (mix.0(n).1, n)).collect(),
        cancelled: BTreeSet::new(),
        renewing: false,
        renewed: BTreeSet::new(),
        calls: 0,
    }));
    let this = long.clone();
    let client = says(move |m, a| result(m, this.lock().unwrap().answer(m, a)));
    let list = |_| std::future::ready(Ok(()));
    let done = cancel_outside(&client, &all(), NOW, list).await.unwrap();
    let count = |is: Whose| (0..letters).filter(|n| mix.0(*n).0 == is).count();
    let (outside, both) = (count(Whose::Outside), count(Whose::Both));
    assert_eq!((done.letters, done.parked), (outside + both, both));
    let cancelling = {
        let mut long = long.lock().unwrap();
        long.renewing = true;
        std::mem::take(&mut long.calls)
    };
    let now = DateTime::from_timestamp(AFTER, 0).unwrap();
    let renewed = renew_inside(&client, &all(), now).await.unwrap();
    assert_eq!(renewed, letters - outside, "each of ours, once");
    let long = long.lock().unwrap();
    assert_eq!(long.renewed.len(), renewed);
    println!("{letters} letters: {cancelling} calls, then {}", long.calls);
    (cancelling, long.calls)
}

/// The calls it took.
async fn cancelled(letters: usize, mix: Mix) -> usize {
    both(letters, mix).await.0
}

/// Ten times what the settings let wait, as notices aren't counted. More of them are parked, and so in
/// one second, than one answer tells.
#[tokio::test]
async fn a_queue_of_any_length_comes_to_its_end() {
    let thirds = Mix(|n| {
        let whose = [Whose::Ours, Whose::Outside, Whose::Both][n % 3];
        (whose, 1_796_083_200 + n as i64 / 7)
    });
    let (cancelling, renewal) = both(100_000, thirds).await;
    let most = 90_000;
    for calls in [cancelling, renewal] {
        assert!(calls <= most, "{calls}: the time is reckoned with so many");
    }
}

/// All in one second, and many of ours before each to outside.
#[tokio::test]
async fn a_long_queue_of_ours_is_renewed_at_the_same_cost() {
    let mostly_ours = Mix(|n| {
        let whose = match n % 100 {
            99 => Whose::Both,
            98 => Whose::Outside,
            _ => Whose::Ours,
        };
        (whose, 1_796_083_200)
    });
    let (cancelling, renewal) = both(100_000, mostly_ours).await;
    assert!(cancelling.max(renewal) <= 90_000);
}

/// Whatever is due first: letters that stay aren't read again for each one behind them.
#[tokio::test]
async fn what_stays_costs_nothing_more() {
    let ours_first = Mix(|n| match n < 99 {
        true => (Whose::Ours, 1_796_083_200),
        false => (Whose::Outside, 1_796_083_201),
    });
    let ours_between = Mix(|n| match n % 100 {
        0 => (Whose::Outside, 1_796_083_200),
        _ => (Whose::Ours, 1_796_083_200),
    });
    let both = Mix(|_| (Whose::Both, 1_796_083_200));
    for (mix, each) in [(ours_first, 4), (ours_between, 4), (both, 8)] {
        let (few, many) = (cancelled(6_000, mix).await, cancelled(12_000, mix).await);
        assert!(many < 12_000 * each / 10, "{many}");
        assert!(many < few * 5 / 2, "{few}, then {many}");
    }
}
