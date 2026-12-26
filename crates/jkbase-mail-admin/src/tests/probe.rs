//! The probe's mailbox: emptied and made anew, and nobody else's touched.

use super::answers::{is_broken, result, says};
use super::logic::{settle, vm, wanted};
use crate::client::{Client, Error};
use crate::fake::{Cut, SECRET, Vm};
use crate::ops::MAX_LISTED;
use crate::probe::{clear_probe, probe_arrived, remake_probe};
use crate::reconcile::Access;
use crate::{Letter, lmtp};
use jkbase_common::mailbox::{HOST_ACCOUNT, INTERNAL_DOMAIN, PROBE_ACCOUNT, PROBE_ADDRESS};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const ANN: &str = "ann@shop.example";

/// With a customer's mailbox, and a letter in it.
async fn with_ann() -> &'static Vm {
    let vm = vm();
    settle(vm, &[wanted(1, ANN, &[], Access::Open)], &[]).await;
    put(vm, ANN, 1);
    vm
}

fn put(vm: &Vm, address: &str, letters: usize) {
    let mut state = vm.state.lock().unwrap();
    for n in 0..letters {
        state.letter(address, &format!("letter {n}")).unwrap();
    }
}

fn holds(vm: &Vm, address: &str) -> Option<usize> {
    let state = vm.state.lock().unwrap();
    let account = state.account_at(address)?;
    Some(state.letters.get(&account).map_or(0, |own| own.len()))
}

/// Changes the probe's account behind the host's back.
fn edit(vm: &Vm, fields: Value) {
    let mut state = vm.state.lock().unwrap();
    let id = state.account_at(PROBE_ADDRESS).unwrap();
    let account = state.accounts.get_mut(&id).unwrap();
    for (k, v) in fields.as_object().unwrap() {
        account[k] = v.clone();
    }
}

fn refused(said: Result<(), Error>, why: &str) {
    match said {
        Err(Error::Refused(said)) if said.contains(why) => {}
        other => panic!("not refused by {why:?}: {other:?}"),
    }
}

#[tokio::test]
async fn the_probes_mailbox_is_emptied_and_no_other() {
    let vm = with_ann().await;
    let client = Client::new(vm, SECRET);
    // An empty one, what earlier runs left, and more than go at once.
    for letters in [0, 3, 450] {
        put(vm, PROBE_ADDRESS, letters);
        clear_probe(&client).await.unwrap();
        assert_eq!(holds(vm, PROBE_ADDRESS), Some(0));
        assert_eq!(holds(vm, ANN), Some(1));
    }
    // More than it does in one go: it says so, and the next goes on.
    put(vm, PROBE_ADDRESS, 1100);
    is_broken(clear_probe(&client).await, "still holds letters");
    assert_eq!(holds(vm, PROBE_ADDRESS), Some(100));
    clear_probe(&client).await.unwrap();
    assert_eq!(holds(vm, PROBE_ADDRESS), Some(0));
    assert_eq!(holds(vm, ANN), Some(1));
}

#[tokio::test]
async fn a_call_that_fails_is_told_and_the_next_makes_it_good() {
    let vm = with_ann().await;
    let client = Client::new(vm, SECRET);
    put(vm, PROBE_ADDRESS, 2);
    for call in ["Email/query", "Email/set"] {
        vm.state.lock().unwrap().refuses = Some(call);
        refused(clear_probe(&client).await, "forbidden");
        assert_eq!(holds(vm, PROBE_ADDRESS), Some(2));
    }
    vm.state.lock().unwrap().refuses = None;
    vm.state.lock().unwrap().lies = true;
    is_broken(clear_probe(&client).await, "still there");
    refused(remake_probe(&client).await, "still there");
    vm.state.lock().unwrap().lies = false;
    clear_probe(&client).await.unwrap();
    assert_eq!(holds(vm, PROBE_ADDRESS), Some(0));
}

/// An account by the probe's name that somebody's mail may be in is left alone by both.
#[tokio::test]
async fn an_account_that_isnt_only_the_probes_is_left_alone() {
    for (is, was) in [
        (
            json!({"aliases": {"0": {"name": "info", "domainId": "DOMAIN", "enable": true}}}),
            json!({"aliases": {}}),
        ),
        (
            json!({"description": "jkbase mb-00000000000000000000000000000007"}),
            json!({"description": null}),
        ),
        (json!({"@type": "Group"}), json!({"@type": "User"})),
        (
            json!({"memberGroupIds": {"x": true}}),
            json!({"memberGroupIds": {}}),
        ),
    ] {
        let vm = with_ann().await;
        let client = Client::new(vm, SECRET);
        put(vm, PROBE_ADDRESS, 1);
        let shop = {
            let state = vm.state.lock().unwrap();
            let mut domains = state.domains.iter();
            let shop = domains.find(|(_, d)| d["name"] == "shop.example");
            shop.unwrap().0.clone()
        };
        let is = is.to_string().replace("DOMAIN", &shop);
        edit(vm, serde_json::from_str(&is).unwrap());
        refused(clear_probe(&client).await, "isn't as the host makes it");
        refused(remake_probe(&client).await, "isn't as the host makes it");
        assert_eq!(holds(vm, PROBE_ADDRESS), Some(1), "{is}");
        edit(vm, was);
        clear_probe(&client).await.unwrap();
    }
}

/// `probe` is a name a customer's mailbox may have too.
#[tokio::test]
async fn a_customers_mailbox_of_that_name_is_another() {
    let vm = vm();
    let theirs = "probe@shop.example";
    settle(vm, &[wanted(1, theirs, &[], Access::Open)], &[]).await;
    put(vm, theirs, 1);
    let client = Client::new(vm, SECRET);
    clear_probe(&client).await.unwrap();
    remake_probe(&client).await.unwrap();
    assert_eq!(holds(vm, theirs), Some(1));
    // Not even with none of our own.
    {
        let mut state = vm.state.lock().unwrap();
        let ours = state.account_at(PROBE_ADDRESS).unwrap();
        state.accounts.remove(&ours);
    }
    refused(clear_probe(&client).await, "no account");
    remake_probe(&client).await.unwrap();
    assert_eq!(holds(vm, theirs), Some(1));
    assert_eq!(holds(vm, PROBE_ADDRESS), Some(0));
}

#[tokio::test]
async fn a_broken_or_missing_probe_is_made_anew_wherever_it_is_cut() {
    for missing in [false, true] {
        for how in [Cut::Unsent, Cut::Unheard] {
            for at in 1.. {
                let vm = with_ann().await;
                let client = Client::new(vm, SECRET);
                let old = vm.state.lock().unwrap().account_at(PROBE_ADDRESS).unwrap();
                match missing {
                    true => drop(vm.state.lock().unwrap().accounts.remove(&old)),
                    false => edit(
                        vm,
                        json!({"roles": {"@type": "Custom", "roleIds": {}}, "permissions":
                            {"@type": "Merge", "disabledPermissions": {"emailReceive": true}}}),
                    ),
                }
                vm.calls.store(0, Ordering::Relaxed);
                *vm.cut.lock().unwrap() = Some((at, how));
                let said = remake_probe(&client).await;
                let calls = vm.calls.load(Ordering::Relaxed);
                *vm.cut.lock().unwrap() = None;
                if said.is_err() {
                    remake_probe(&client).await.unwrap();
                }
                let state = vm.state.lock().unwrap();
                let new = state.account_at(PROBE_ADDRESS).unwrap();
                assert_ne!(new, old);
                let is = &state.accounts[&new];
                assert_eq!(is["roles"], json!({"@type": "User"}));
                assert_eq!(is["permissions"], json!({"@type": "Inherit"}));
                assert_eq!(is["credentials"], json!({}), "nobody signs in");
                assert_eq!(is["quotas"], json!({"maxDiskQuota": 64 << 20}));
                drop(state);
                assert_eq!(holds(vm, ANN), Some(1));
                if at > calls {
                    assert!(said.is_ok(), "{said:?}");
                    break;
                }
                assert!(said.is_err(), "cut at {at} of {calls}");
            }
        }
    }
}

/// Its address taken by another account: that one stays, and the host hears.
#[tokio::test]
async fn an_address_that_is_taken_is_told() {
    let vm = with_ann().await;
    {
        let mut state = vm.state.lock().unwrap();
        let ours = state.account_at(PROBE_ADDRESS).unwrap();
        let domain = state.accounts.remove(&ours).unwrap()["domainId"].clone();
        let ann = state.account_at(ANN).unwrap();
        let alias = json!({"0": {"name": PROBE_ACCOUNT, "domainId": domain, "enable": true}});
        state.accounts.get_mut(&ann).unwrap()["aliases"] = alias;
    }
    let client = Client::new(vm, SECRET);
    refused(clear_probe(&client).await, "no account");
    refused(remake_probe(&client).await, "primaryKeyViolation");
    assert_eq!(holds(vm, ANN), Some(1));
}

type Extra = fn(&str, &Value) -> Option<Value>;

/// Answers as a VM does whose probe has one letter, but for `extra`; and counts the calls.
async fn hostile(extra: Extra) -> (Result<(), Error>, usize) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let client = says(move |method, asked| {
        counted.fetch_add(1, Ordering::Relaxed);
        let manual = json!({"@type": "Manual"});
        let usual = || match method {
            "x:Domain/query" => json!({"ids": ["d"]}),
            "x:Domain/get" => json!({"list": [{"id": "d", "name": INTERNAL_DOMAIN,
                "dkimManagement": manual, "dnsManagement": manual,
                "certificateManagement": manual}]}),
            "x:Account/query" => json!({"ids": ["p"]}),
            "x:Account/get" => json!({"list": [{"id": "p", "@type": "User",
                "name": PROBE_ACCOUNT, "domainId": "d"}]}),
            "Email/query" => json!({"ids": ["m"]}),
            _ => json!({"destroyed": asked["destroy"]}),
        };
        result(method, extra(method, asked).unwrap_or_else(usual))
    });
    let said = clear_probe(&client).await;
    (said, calls.load(Ordering::Relaxed))
}

#[tokio::test]
async fn hostile_answers_come_to_an_end() {
    let cases: [(Extra, &str); 9] = [
        // The same letter for ever, and new ones for ever.
        (|_, _| None, "still there"),
        (
            |m, _| {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let id = || format!("m{}", NEXT.fetch_add(1, Ordering::Relaxed));
                (m == "Email/query").then(|| json!({"ids": [id(), id()]}))
            },
            "still holds letters",
        ),
        (
            |m, _| {
                let ids = (0..201).map(|n| format!("m{n}")).collect::<Vec<_>>();
                (m == "Email/query").then(|| json!({"ids": ids}))
            },
            "more ids than asked for",
        ),
        (
            |m, _| (m == "Email/query").then(|| json!({"ids": ["a b"]})),
            "an id that is none",
        ),
        (
            |m, _| (m == "Email/query").then(|| json!({"ids": [7]})),
            "an id that is none",
        ),
        (|m, _| (m == "Email/query").then(|| json!({})), "no ids"),
        (
            |m, _| (m == "Email/set").then(|| json!({"destroyed": ["other"]})),
            "not said to be done",
        ),
        (
            |m, _| (m == "x:Domain/query").then(|| json!({"ids": vec!["d"; 11]})),
            "more ids than asked for",
        ),
        (
            |m, _| (m == "x:Account/query").then(|| json!({"ids": ["p\r\n"]})),
            "an id that is none",
        ),
    ];
    for (extra, why) in cases {
        let (said, calls) = hostile(extra).await;
        is_broken(said, why);
        assert!(calls <= 15, "{why}: {calls} calls");
    }
    // Answers near the most one may have add up to an end as well.
    let (said, calls) = hostile(|m, _| {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = format!("m{}", NEXT.fetch_add(1, Ordering::Relaxed));
        (m == "Email/query").then(|| json!({"ids": [id], "x": "a".repeat(1_000_000)}))
    })
    .await;
    is_broken(said, "too much");
    assert!(calls <= 4 + 2 * MAX_LISTED / 1_000_000 + 1, "{calls}");
}

/// Another account than the one asked for, given out as the probe's.
#[tokio::test]
async fn an_account_by_another_name_is_not_the_probes() {
    let others: [Extra; 2] = [
        |m, _| {
            let host = json!({"id": "p", "@type": "User", "name": HOST_ACCOUNT, "domainId": "d"});
            (m == "x:Account/get").then(|| json!({ "list": [host] }))
        },
        |m, _| {
            let ann = json!({"id": "p", "@type": "User", "name": PROBE_ACCOUNT, "domainId": "e"});
            (m == "x:Account/get").then(|| json!({ "list": [ann] }))
        },
    ];
    for other in others {
        let (said, calls) = hostile(other).await;
        refused(said, "no account");
        assert_eq!(calls, 4, "nothing about letters was asked");
    }
}

/// With no sender, so that nothing is ever sent back about it.
#[test]
fn a_probe_can_be_sent() {
    let message = b"Subject: probe\r\n\r\nprobe\r\n";
    Letter::new("", PROBE_ADDRESS, PROBE_ADDRESS, message).unwrap();
    let at_probe = lmtp::Letter::new(PROBE_ADDRESS, "", "", message);
    assert!(at_probe.is_err(), "a mailbox is always named");
}

/// By its name, in the probe's mailbox and no other.
#[tokio::test]
async fn the_letter_that_arrived_is_known_by_its_name() {
    let vm = with_ann().await;
    let client = Client::new(vm, SECRET);
    let text = "Message-ID: <one@internal>\r\n\r\nprobe\r\n";
    assert!(!probe_arrived(&client, "one@internal").await.unwrap());
    vm.state.lock().unwrap().letter(ANN, text).unwrap();
    assert!(!probe_arrived(&client, "one@internal").await.unwrap());
    put(vm, PROBE_ADDRESS, 2);
    vm.state.lock().unwrap().letter(PROBE_ADDRESS, text);
    assert!(probe_arrived(&client, "one@internal").await.unwrap());
    assert!(!probe_arrived(&client, "two@internal").await.unwrap());
}

#[tokio::test]
async fn an_answer_that_names_no_letter_is_no_arrival() {
    let vm = with_ann().await;
    put(vm, PROBE_ADDRESS, 1);
    vm.state.lock().unwrap().refuses = Some("get");
    assert!(probe_arrived(&Client::new(vm, SECRET), "x").await.is_err());
}
