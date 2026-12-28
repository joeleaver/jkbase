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
const LONG: &str = "2027-01-20T00:00:00Z";

fn table() -> Vec<Wanted> {
    vec![Wanted {
        id: format!("mb-{:032x}", 1),
        address: BOB.into(),
        aliases: vec!["b/o~b@a.example".into()],
        quota_bytes: 1,
        access: Access::Open,
        account_id: None,
        deletion: 0,
        passwords: Vec::new(),
    }]
}

fn now() -> DateTime<Utc> {
    "2026-12-28T00:00:00.7Z".parse().unwrap()
}

fn vm(queued: Vec<Value>) -> &'static Vm {
    let vm = Vm::new();
    vm.state.lock().unwrap().queued = queued;
    Box::leak(Box::new(vm))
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
    let mut tries = letter("tries", FRIEND, &[BOB]);
    tries["recipients"][BOB]["expires"] = json!({"@type": "Attempts", "expiresAttempts": 5});
    let mut done = letter("done", FRIEND, &[BOB, "b/o~b@a.example"]);
    done["recipients"][BOB]["status"] = json!({"@type": "Completed"});
    let out = letter("out", BOB, &[FRIEND]);
    let vm = vm(vec![mixed, long, tries, done, out]);
    let client = Client::new(vm, SECRET);

    assert_eq!(renew_inside(&client, &table(), now()).await.unwrap(), 2);
    assert_eq!(end(vm, 0, BOB), NEW);
    assert_eq!(
        vm.state.lock().unwrap().queued[0]["recipients"][FRIEND],
        parked
    );
    assert_eq!(end(vm, 1, BOB), LONG);
    assert_eq!(end(vm, 2, BOB), Value::Null);
    assert_eq!(end(vm, 3, BOB), OLD);
    assert_eq!(end(vm, 3, "b/o~b@a.example"), NEW);
    assert_eq!(end(vm, 4, FRIEND), OLD);
    assert_eq!(renew_inside(&client, &table(), now()).await.unwrap(), 0);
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
