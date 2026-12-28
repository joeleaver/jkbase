//! Letters to our own mailboxes outlast a restore's hold (`crate::renew`).

use crate::fake::queue::letter;
use crate::fake::{SECRET, Vm};
use crate::queue::PARKED;
use crate::*;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

const BOB: &str = "bob@a.example";
const FRIEND: &str = "friend@elsewhere.example";
const OLD: &str = "2026-12-04T00:00:00Z";
const NEW: &str = "2026-12-31T00:00:00Z";
const NEVER: &str = "1969-12-31T23:59:59Z";
const LONG: &str = "2027-01-20T00:00:00Z";

fn table() -> AllMailboxes {
    let bob = Wanted {
        id: format!("mb-{:032x}", 1),
        address: BOB.into(),
        aliases: vec!["b/o~b@a.example".into()],
        quota_bytes: 1,
        access: Access::Open,
        account_id: None,
        deletion: 0,
        passwords: Vec::new(),
    };
    AllMailboxes::of_rows([Ok::<_, ()>(bob)]).unwrap()
}

fn now() -> DateTime<Utc> {
    "2026-12-28T00:00:00.7Z".parse().unwrap()
}

fn vm(queued: Vec<Value>) -> &'static Vm {
    let vm = Vm::new();
    vm.state.lock().unwrap().queued = queued;
    Box::leak(Box::new(vm))
}

fn notice(vm: &Vm, letter: usize, to: &str) -> Value {
    vm.state.lock().unwrap().queued[letter]["recipients"][to]["notifyDue"].clone()
}

fn end(vm: &Vm, letter: usize, to: &str) -> Value {
    vm.state.lock().unwrap().queued[letter]["recipients"][to]["expires"]["expiresAt"].clone()
}

#[tokio::test]
async fn ours_get_three_days_and_nothing_else_is_touched() {
    let mut mixed = letter("mixed", "a@a.example", &[BOB, FRIEND]);
    let parked = json!({"status": {"@type": "Scheduled"}, "retryDue": PARKED, "notifyDue": PARKED,
        "expires": {"@type": "Ttl", "expiresAt": PARKED}});
    mixed["recipients"][FRIEND] = parked.clone();
    let mut long = letter("long", FRIEND, &[BOB]);
    long["recipients"][BOB]["expires"]["expiresAt"] = LONG.into();
    long["recipients"][BOB]["notifyDue"] = LONG.into();
    let mut tries = letter("tries", FRIEND, &[BOB]);
    tries["recipients"][BOB]["expires"] =
        json!({"@type": "Attempts", "expiresAttempts": 5, "expiresAt": LONG});
    // As the program says "never again".
    tries["recipients"][BOB]["notifyDue"] = NEVER.into();
    let mut done = letter("done", FRIEND, &[BOB, "b/o~b@a.example"]);
    done["recipients"][BOB]["status"] = json!({"@type": "Completed"});
    let out = letter("out", BOB, &[FRIEND]);
    let vm = vm(vec![mixed, long, tries, done, out]);
    let client = Client::new(vm, SECRET);

    assert_eq!(renew_inside(&client, &table(), now()).await.unwrap(), 2);
    assert_eq!(
        (end(vm, 0, BOB), notice(vm, 0, BOB)),
        (NEW.into(), NEW.into())
    );
    assert_eq!(
        vm.state.lock().unwrap().queued[0]["recipients"][FRIEND],
        parked
    );
    assert_eq!(
        (end(vm, 1, BOB), notice(vm, 1, BOB)),
        (LONG.into(), LONG.into())
    );
    assert_eq!(
        (end(vm, 2, BOB), notice(vm, 2, BOB)),
        (LONG.into(), NEVER.into())
    );
    assert_eq!(end(vm, 3, BOB), OLD);
    assert_eq!(end(vm, 3, "b/o~b@a.example"), NEW);
    assert_eq!(end(vm, 4, FRIEND), OLD);
    assert_eq!(renew_inside(&client, &table(), now()).await.unwrap(), 0);
}

/// The program tells a writer that a letter is late before it tries it, however long it still has.
#[tokio::test]
async fn a_letter_with_time_left_is_no_longer_late_either() {
    let mut late = letter("late", FRIEND, &[BOB]);
    late["recipients"][BOB]["expires"]["expiresAt"] = LONG.into();
    let vm = vm(vec![late]);
    let client = Client::new(vm, SECRET);
    assert_eq!(renew_inside(&client, &table(), now()).await.unwrap(), 1);
    assert_eq!(
        (end(vm, 0, BOB), notice(vm, 0, BOB)),
        (LONG.into(), NEW.into())
    );
}

/// Its writer has had the last notice there is, and gets no second one.
#[tokio::test]
async fn never_again_stays_so_where_the_end_moves() {
    // The second is what the shipped formatter makes of it.
    for never in [NEVER, "1970-01-01T00:00:255Z"] {
        let mut told = letter("told", FRIEND, &[BOB]);
        told["recipients"][BOB]["notifyDue"] = never.into();
        let vm = vm(vec![told]);
        let client = Client::new(vm, SECRET);
        assert_eq!(renew_inside(&client, &table(), now()).await.unwrap(), 1);
        assert_eq!(
            (end(vm, 0, BOB), notice(vm, 0, BOB)),
            (NEW.into(), never.into())
        );
        // Not named at all, so not written back either.
        let state = vm.state.lock().unwrap();
        let sets = state.asked.iter().filter(|(m, _)| m.ends_with("/set"));
        let patches: Vec<_> = sets.map(|(_, a)| &a["update"]["told"]).collect();
        let only = format!("recipients/{BOB}/expires");
        assert_eq!(patches.len(), 1);
        assert!(patches[0].as_object().unwrap().keys().eq([&only]));
    }
}

/// Those due by nothing but the dates that change leave their place, the others keep it.
#[tokio::test]
async fn both_ways_round_a_page_of_one_second_is_gone_through() {
    // Fewer to an answer than are due in one second.
    let queued = (0..1000).map(|n| {
        let mut l = letter(&format!("l{n}"), FRIEND, &[BOB]);
        if n % 3 == 0 {
            l["recipients"][BOB]["retryDue"] = LONG.into();
        }
        l
    });
    let mut queued: Vec<Value> = queued.collect();
    // In the same second too, and behind all of them.
    for l in &mut queued {
        l["recipients"][BOB]["notifyDue"] = "2026-12-01T00:00:00Z".into();
    }
    let vm = vm(queued);
    vm.state.lock().unwrap().page = 70;
    let client = Client::new(vm, SECRET);
    let done = renew_inside(&client, &table(), now()).await.unwrap();
    assert_eq!(done, 1000);
    for n in 0..1000 {
        assert_eq!(
            (end(vm, n, BOB), notice(vm, n, BOB)),
            (NEW.into(), NEW.into())
        );
    }
}

/// A letter that is parked beside ours is changed for ours alone, and one parked alone not even read.
#[tokio::test]
async fn the_parked_are_not_woken_after_a_real_cancelling() {
    let gone = "nobody@a.example";
    let vm = vm(vec![
        letter("mixed", "a@a.example", &[BOB, FRIEND]),
        letter("hidden", "a@a.example", &[BOB, gone]),
    ]);
    let client = Client::new(vm, SECRET);
    let table = table();
    let list = |_| std::future::ready(Ok(()));
    let cancel = || cancel_outside(&client, &table, 1_798_000_000_000_007, list);
    assert_eq!(cancel().await.unwrap().parked, 2);
    let outside = |vm: &Vm| {
        let state = vm.state.lock().unwrap();
        let of = |n: usize, to: &str| state.queued[n]["recipients"][to].clone();
        [of(0, FRIEND), of(1, gone)]
    };
    let parked = outside(vm);
    assert_eq!(renew_inside(&client, &table, now()).await.unwrap(), 2);
    assert_eq!(outside(vm), parked);
    // The last cancelling finds nothing new, and the renewal nothing after it.
    let again = cancel().await.unwrap();
    assert_eq!((again.letters, again.parked), (0, 2));
    assert_eq!(renew_inside(&client, &table, now()).await.unwrap(), 0);
}

/// More than a page, and each changed letter goes to the end of the order when it was due by nothing
/// but those dates.
#[tokio::test]
async fn none_of_a_long_queue_is_passed_over() {
    let queued = (0..2 * QUEUE_PORTION + 50).map(|n| {
        let mut l = letter(&format!("l{n}"), FRIEND, &[BOB]);
        l["recipients"][BOB]["retryDue"] = LONG.into();
        l["recipients"][BOB]["expires"]["expiresAt"] = json!(if n % 3 == 0 { LONG } else { OLD });
        l["recipients"][BOB]["notifyDue"] = json!(if n % 3 == 0 { LONG } else { OLD });
        l
    });
    let vm = vm(queued.collect());
    let client = Client::new(vm, SECRET);
    let done = renew_inside(&client, &table(), now()).await.unwrap();
    let all = 2 * QUEUE_PORTION + 50;
    assert_eq!(done, all - all.div_ceil(3));
    for n in 0..all {
        assert!(end(vm, n, BOB) != OLD && notice(vm, n, BOB) != OLD, "{n}");
    }
}

/// Its yes doesn't count.
#[tokio::test(start_paused = true)]
async fn a_vm_that_changes_nothing_is_no_success() {
    let vm = vm(vec![letter("ours", FRIEND, &[BOB])]);
    vm.state.lock().unwrap().lies = true;
    let client = Client::new(vm, SECRET);
    let e = renew_inside(&client, &table(), now()).await.unwrap_err();
    assert!(e.to_string().contains("still run out"), "{e}");
    {
        let mut state = vm.state.lock().unwrap();
        (state.lies, state.refuses) = (false, Some("ours"));
    }
    assert!(renew_inside(&client, &table(), now()).await.is_err());
}
