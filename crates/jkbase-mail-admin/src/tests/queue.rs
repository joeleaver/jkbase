//! What waits in a restored disk's queue (`crate::queue`), against the stand-in and against liars.

use super::answers::{is_broken, result, says};
use crate::fake::queue::letter;
use crate::fake::{Cut, SECRET, Vm};
use crate::queue::PARKED;
use crate::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const ALICE: &str = "alice@a.example";
const BOB: &str = "bob@a.example";
const FRIEND: &str = "friend@elsewhere.example";

fn mailbox(n: u32, address: &str, aliases: &[&str], access: Access) -> Wanted {
    Wanted {
        id: format!("mb-{n:032x}"),
        address: address.into(),
        aliases: aliases.iter().map(|a| a.to_string()).collect(),
        quota_bytes: 1,
        access,
        account_id: None,
        deletion: 0,
        passwords: Vec::new(),
    }
}

fn table() -> Vec<Wanted> {
    vec![
        mailbox(1, ALICE, &["al@b.example"], Access::Open),
        mailbox(2, BOB, &[], Access::Deleted),
        mailbox(3, "old@a.example", &[], Access::Purge),
    ]
}

fn vm(queued: Vec<Value>) -> &'static Vm {
    let vm = Vm::new();
    vm.state.lock().unwrap().queued = queued;
    Box::leak(Box::new(vm))
}

/// One run, and what it listed. Each letter was untouched when it was listed.
async fn cancel(vm: &'static Vm) -> (Result<Cancelled, Error>, Vec<OutsideLetter>) {
    let listed = Mutex::new(Vec::new());
    let client = Client::new(vm, SECRET);
    let list = |letters: Vec<OutsideLetter>| {
        let state = vm.state.lock().unwrap();
        for l in &letters {
            let waits = state.queued.iter().find(|q| q["id"] == *l.id).unwrap();
            for to in &l.to {
                let r = &waits["recipients"][to];
                assert_eq!(r["status"]["@type"], "Scheduled", "{to}");
                assert_ne!(r["retryDue"], PARKED, "{to}");
            }
        }
        listed.lock().unwrap().extend(letters);
        std::future::ready(Ok(()))
    };
    let done = cancel_outside(&client, &table(), list).await;
    (done, listed.into_inner().unwrap())
}

fn waiting(vm: &Vm) -> Vec<String> {
    let state = vm.state.lock().unwrap();
    let ids = state.queued.iter().map(|l| l["id"].as_str().unwrap());
    ids.map(str::to_string).collect()
}

#[tokio::test]
async fn outside_is_cancelled_and_ours_stay() {
    let mut sent = letter("sent", ALICE, &[FRIEND, BOB]);
    sent["recipients"][FRIEND]["status"] = json!({"@type": "Completed"});
    let mut late = letter("late", ALICE, &[FRIEND, BOB]);
    late["recipients"][BOB]["status"] = json!({"@type": "Completed"});
    late["recipients"][FRIEND]["status"] = json!({"@type": "TemporaryFailure"});
    let vm = vm(vec![
        letter("out", ALICE, &[FRIEND, "a/b~c@elsewhere.example"]),
        letter("ours", FRIEND, &["Alice+shop@A.example", "AL@b.example"]),
        letter("deleted", FRIEND, &[BOB]),
        letter("probe", "<>", &["probe@jkbase.internal"]),
        // Nobody of ours: no such mailbox, one that is being purged, no address at all.
        letter("nobody", ALICE, &["nobody@a.example"]),
        letter("purged", ALICE, &["old@a.example"]),
        letter("nonsense", ALICE, &["nonsense"]),
        letter("mixed", ALICE, &[BOB, FRIEND]),
        sent,
        letter("bounce", "<>", &[FRIEND]),
    ]);
    // `late` was tried before, which `cancel` takes for touched: so on its own.
    let (done, listed) = cancel(vm).await;
    let cancelled = Cancelled {
        letters: 6,
        parked: 1,
    };
    assert_eq!(done.unwrap(), cancelled);
    assert_eq!(waiting(vm), ["ours", "deleted", "probe", "mixed", "sent"]);
    let ids: Vec<&str> = listed.iter().map(|l| &*l.id).collect();
    let should = ["out", "nobody", "purged", "nonsense", "mixed", "bounce"];
    assert_eq!(ids, should);
    assert_eq!(listed[0].to, ["a/b~c@elsewhere.example", FRIEND]);
    assert_eq!(listed[4].to, [FRIEND]);
    assert_eq!((&*listed[0].from, &*listed[5].from), (ALICE, "<>"));
    assert_eq!(listed[0].queued_at.unwrap().timestamp(), 1_796_083_200);

    // Put off by its next notice alone: it would still go out.
    let mut off = letter("off", ALICE, &[FRIEND, BOB]);
    off["recipients"][FRIEND]["notifyDue"] = PARKED.into();
    off["recipients"][BOB]["status"] = json!({"@type": "Completed"});
    vm.state.lock().unwrap().queued = vec![late, off];
    let list = |l: Vec<OutsideLetter>| {
        assert!(l.iter().all(|l| l.to == [FRIEND]));
        std::future::ready(Ok(()))
    };
    let client = Client::new(vm, SECRET);
    let done = cancel_outside(&client, &table(), list).await.unwrap();
    assert_eq!((done.letters, done.parked), (2, 0));
    assert!(waiting(vm).is_empty());
}

/// Taking somebody out of a letter that stays would tell its writer that it failed.
#[tokio::test]
async fn the_writer_hears_nothing_and_nothing_goes_out() {
    let vm = vm(vec![
        letter("mixed", ALICE, &[BOB, FRIEND]),
        letter("out", ALICE, &[FRIEND]),
    ]);
    cancel(vm).await.0.unwrap();
    let client = Client::new(vm, SECRET);
    // No room for it at Bob's yet, which is worth a notice of its own: not of the outside one.
    let told = |vm: &Vm| std::mem::take(&mut vm.state.lock().unwrap().notices).len();
    vm.state.lock().unwrap().queued[0]["recipients"][BOB]["notifyDue"] = PARKED.into();
    vm.state.lock().unwrap().turn(&[BOB]);
    assert_eq!(clear_parked(&client).await.unwrap(), 1);
    // Said again: parked isn't new.
    let (done, listed) = cancel(vm).await;
    let same = Cancelled {
        letters: 0,
        parked: 1,
    };
    assert_eq!((done.unwrap(), listed), (same, vec![]));
    vm.state.lock().unwrap().turn(&[]);
    assert_eq!(waiting(vm), ["mixed"]);
    // A letter of today's is nobody's business.
    let new = letter("new", ALICE, &[FRIEND]);
    vm.state.lock().unwrap().queued.push(new);
    assert_eq!(clear_parked(&client).await.unwrap(), 0);
    assert_eq!(waiting(vm), ["new"]);
    assert_eq!(told(vm), 0);
    assert_eq!(vm.state.lock().unwrap().sent, [BOB]);
}

#[tokio::test]
async fn a_long_queue_is_listed_at_once_and_gone_through_to_its_end() {
    let ours = (0..1100).map(|n| letter(&format!("a{n}"), FRIEND, &[ALICE]));
    let outside = (0..1100).map(|n| letter(&format!("b{n}"), ALICE, &[FRIEND]));
    let vm = vm(ours.chain(outside).collect());
    // The store's "so many more" is what one call brings.
    let mut calls = Vec::new();
    let list = |letters: Vec<OutsideLetter>| {
        calls.push(letters.len());
        std::future::ready(Ok(()))
    };
    let client = Client::new(vm, SECRET);
    let done = cancel_outside(&client, &table(), list).await.unwrap();
    assert_eq!((done.letters, calls), (1100, vec![1100]));
    assert_eq!(waiting(vm).len(), 1100);
}

/// Cut at every call, both ways, and said again: each is listed before it is touched, and the end
/// is the same.
#[tokio::test]
async fn cut_anywhere_the_next_run_makes_it_good() {
    let mut cuts = 0;
    for how in [Cut::Unsent, Cut::Unheard] {
        for at in 1.. {
            let mut queued: Vec<_> = (0..25)
                .map(|n| letter(&format!("out{n}"), ALICE, &[FRIEND]))
                .collect();
            queued.push(letter("mixed", ALICE, &[BOB, FRIEND]));
            let vm = vm(queued);
            *vm.cut.lock().unwrap() = Some((at, how));
            let (first, mut listed) = cancel(vm).await;
            if first.is_ok() {
                break;
            }
            cuts += 1;
            let (second, more) = cancel(vm).await;
            assert_eq!(second.unwrap().parked, 1);
            listed.extend(more);
            let ids: BTreeSet<&str> = listed.iter().map(|l| &*l.id).collect();
            assert_eq!(ids.len(), 26, "{how:?} {at}");
            assert_eq!(waiting(vm), ["mixed"]);
        }
    }
    assert!(cuts > 10, "{cuts}");
}

#[tokio::test]
async fn what_isnt_written_down_isnt_cancelled() {
    let vm = vm(vec![letter("out", ALICE, &[FRIEND])]);
    let client = Client::new(vm, SECRET);
    let no = |_| std::future::ready(Err(anyhow::anyhow!("the disk is full")));
    is_broken(cancel_outside(&client, &table(), no).await, "disk is full");
    assert!(vm.state.lock().unwrap().asked.is_empty());
}

/// "Done" isn't believed, nor is a refusal the end of the others.
#[tokio::test(start_paused = true)]
async fn only_an_empty_queue_is_the_end() {
    let vm = vm(vec![
        letter("out", ALICE, &[FRIEND]),
        letter("x", BOB, &[FRIEND]),
    ]);
    vm.state.lock().unwrap().lies = true;
    let (done, listed) = cancel(vm).await;
    is_broken(done, "still wait");
    assert_eq!(listed.len(), 2, "each once");
    vm.state.lock().unwrap().lies = false;
    vm.state.lock().unwrap().refuses = Some("x");
    is_broken(cancel(vm).await.0, "still wait");
    assert_eq!(waiting(vm), ["x"]);
    vm.state.lock().unwrap().refuses = None;
    assert_eq!(cancel(vm).await.0.unwrap().letters, 1);
}

/// A queue without an end, one that is always new, and one that is told ever so slowly.
#[tokio::test(start_paused = true)]
async fn a_liar_doesnt_keep_the_host() {
    let calls = Arc::new(AtomicUsize::new(0));
    let endless = |fresh: bool| {
        let calls = calls.clone();
        calls.store(0, Ordering::Relaxed);
        says(move |m, a| {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            let from = a["position"].as_u64().unwrap_or(0) as usize;
            result(
                m,
                match m {
                    "x:QueuedMessage/query" if fresh && from > 0 => json!({"ids": []}),
                    "x:QueuedMessage/query" if fresh => json!({"ids": [format!("n{n}")]}),
                    "x:QueuedMessage/query" => {
                        let ids: Vec<_> = (from..from + 5000).map(|i| format!("i{i}")).collect();
                        json!({"ids": ids})
                    }
                    "x:QueuedMessage/get" => {
                        let ids = a["ids"].as_array().unwrap().iter();
                        let all = ids.map(|i| letter(i.as_str().unwrap(), ALICE, &[FRIEND]));
                        json!({"list": all.collect::<Vec<_>>()})
                    }
                    _ => json!({"updated": a["update"]}),
                },
            )
        })
    };
    let list = |_| std::future::ready(Ok(()));
    let done = cancel_outside(&endless(false), &table(), list).await;
    is_broken(done, "too many");
    assert!(calls.load(Ordering::Relaxed) < 10);
    let done = cancel_outside(&endless(true), &table(), list).await;
    is_broken(done, "still wait");
    assert!(calls.load(Ordering::Relaxed) < 50);

    // As much as an answer holds, again and again.
    let huge = says(|m, a| {
        let ids: Vec<_> = (0..2000).map(|i| format!("i{i}")).collect();
        let first = a["position"].as_u64().unwrap_or(0) == 0;
        let said = match m {
            "x:QueuedMessage/query" => json!({"ids": if first { ids } else { vec![] }}),
            _ => {
                let to = format!("{}@elsewhere.example", "x".repeat(80_000));
                let ids = a["ids"].as_array().unwrap().iter();
                let all = ids.map(|i| letter(i.as_str().unwrap(), ALICE, &[&to]));
                json!({"list": all.collect::<Vec<_>>()})
            }
        };
        result(m, said)
    });
    is_broken(
        cancel_outside(&huge, &table(), list).await,
        "too much to keep",
    );

    // A list that never comes back stands for calls that all take their ten seconds.
    let never = |_| std::future::pending::<anyhow::Result<()>>();
    let began = tokio::time::Instant::now();
    let done = cancel_outside(&endless(true), &table(), never).await;
    is_broken(done, "the queue took over");
    assert!(began.elapsed().as_secs() <= 20 * 60);

    for said in [
        json!({"id": "i1", "recipients": {FRIEND: {}}}),
        json!({"id": "i1", "recipients": [FRIEND]}),
        json!({"id": "i2", "recipients": {}}),
    ] {
        let client = says(move |m, _| {
            let list = json!({"ids": ["i1"], "list": [said.clone()]});
            result(m, list)
        });
        assert!(cancel_outside(&client, &table(), list).await.is_err());
    }
}
