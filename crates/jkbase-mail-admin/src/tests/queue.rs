//! What waits in a restored disk's queue (`crate::queue`), against the stand-in and against liars.

use super::answers::{is_broken, result, says};
use crate::fake::queue::{NEVER, dues, letter};
use crate::fake::{Cut, SECRET, Vm};
use crate::queue::{MAX_STEPS, PARKED, Run, Stamp, TOP, Whom};
use crate::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(super) const ALICE: &str = "alice@a.example";
pub(super) const BOB: &str = "bob@a.example";
pub(super) const FRIEND: &str = "friend@elsewhere.example";
/// On the project's domain, but nobody's now: in the same queue of the VM as Bob.
const FORMER: &str = "former@a.example";
/// When the disk was restored, by the host's clock in microseconds.
pub(super) const NOW: u64 = 1_798_000_000_000_007;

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

pub(super) fn all() -> AllMailboxes {
    AllMailboxes::of_rows(table().into_iter().map(Ok::<_, ()>)).unwrap()
}

pub(super) fn vm(queued: Vec<Value>) -> &'static Vm {
    let vm = Vm::new();
    vm.state.lock().unwrap().queued = queued;
    Box::leak(Box::new(vm))
}

pub(super) fn is_parked(letter: &Value, who: &str) -> bool {
    letter["recipients"][who]["retryDue"].as_str().unwrap() >= PARKED
}

/// One run, and what it listed. Each letter was untouched when it was listed.
async fn cancel(vm: &'static Vm) -> (Result<Cancelled, Error>, Vec<OutsideLetter>) {
    cancel_at(vm, NOW).await
}

async fn cancel_at(
    vm: &'static Vm,
    restored_at: u64,
) -> (Result<Cancelled, Error>, Vec<OutsideLetter>) {
    let listed = Mutex::new(Vec::new());
    let client = Client::new(vm, SECRET);
    let list = |letters: Arc<Vec<OutsideLetter>>| {
        let state = vm.state.lock().unwrap();
        for l in letters.iter() {
            let waits = state.queued.iter().find(|q| q["id"] == *l.id).unwrap();
            for to in &l.to {
                let r = &waits["recipients"][to];
                assert_eq!(r["status"]["@type"], "Scheduled", "{to}");
                let retry = r["retryDue"].as_str().unwrap();
                assert!(retry < PARKED || restored_at != NOW, "{to}");
            }
        }
        listed.lock().unwrap().extend(letters.iter().cloned());
        std::future::ready(Ok(()))
    };
    let done = cancel_outside(&client, &all(), restored_at, list).await;
    (done, listed.into_inner().unwrap())
}

pub(super) fn waiting(vm: &Vm) -> Vec<String> {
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
    assert!(listed.iter().all(|l| l.stays == (l.id == "mixed")));
    assert_eq!((&*listed[0].from, &*listed[5].from), (ALICE, "<>"));
    assert_eq!(listed[0].queued_at.unwrap().timestamp(), 1_796_083_200);

    vm.state.lock().unwrap().queued = vec![late];
    let list = |l: Arc<Vec<OutsideLetter>>| {
        assert!(l.iter().all(|l| l.to == [FRIEND] && !l.stays));
        std::future::ready(Ok(()))
    };
    let client = Client::new(vm, SECRET);
    let done = cancel_outside(&client, &all(), NOW, list).await.unwrap();
    assert_eq!((done.letters, done.parked), (1, 0));
    assert!(waiting(vm).is_empty());
}

/// Each of the three dates lets something out: the letter, a notice of delay, one of failure.
#[tokio::test]
async fn parked_is_only_who_has_all_three_dates_put_off() {
    let end = json!({"@type": "Ttl", "expiresAt": PARKED});
    let dates = [
        ("retryDue", PARKED.into()),
        ("notifyDue", PARKED.into()),
        ("expires", end),
    ];
    for (without, _) in &dates {
        let mut half = letter("half", ALICE, &[BOB, FRIEND]);
        for (name, date) in dates.iter().filter(|(name, _)| name != without) {
            half["recipients"][FRIEND][*name] = date.clone();
        }
        let vm = vm(vec![half]);
        let list = |_| std::future::ready(Ok(()));
        let client = Client::new(vm, SECRET);
        let done = cancel_outside(&client, &all(), NOW, list).await.unwrap();
        assert_eq!((done.letters, done.parked), (1, 1), "{without}");
        let now = vm.state.lock().unwrap().queued[0]["recipients"][FRIEND].clone();
        for at in [
            &now["retryDue"],
            &now["notifyDue"],
            &now["expires"]["expiresAt"],
        ] {
            assert!(at.as_str().unwrap() >= PARKED, "{without}");
        }
    }
}

/// A mailbox that isn't in it would lose the mail that waits for it.
#[test]
fn a_row_that_cant_be_read_refuses_the_whole() {
    let mut rows: Vec<_> = table().into_iter().map(Ok).collect();
    rows.push(Err("unreadable"));
    assert_eq!(AllMailboxes::of_rows(rows).unwrap_err(), "unreadable");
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

/// Ours stay and stop nothing, each
/// portion is gone before the next is listed, and no more than one is held.
#[tokio::test]
async fn a_mixed_queue_is_gone_through_in_portions() {
    const EACH: usize = 300;
    let queued = (0..EACH).flat_map(|n| {
        let ours = letter(&format!("a{n}"), FRIEND, &[ALICE]);
        let to: &[&str] = if n % 100 == 0 {
            &[FRIEND, BOB]
        } else {
            &[FRIEND]
        };
        [ours, letter(&format!("b{n}"), ALICE, to)]
    });
    let vm = vm(queued.collect());
    // Less than it is asked for, and all of it due in one second.
    vm.state.lock().unwrap().page = 300;
    let (mut most, mut before) = (0, Vec::<OutsideLetter>::new());
    let list = |letters: Arc<Vec<OutsideLetter>>| {
        most = most.max(letters.len());
        let state = vm.state.lock().unwrap();
        for old in &before {
            let there = state.queued.iter().find(|q| q["id"] == *old.id);
            let parked = there.map(|q| is_parked(q, FRIEND));
            assert_eq!(parked, old.stays.then_some(true), "{}", old.id);
        }
        before = letters.to_vec();
        std::future::ready(Ok(()))
    };
    let client = Client::new(vm, SECRET);
    let done = cancel_outside(&client, &all(), NOW, list).await.unwrap();
    assert_eq!((done.letters, done.parked), (EACH, EACH / 100));
    assert_eq!(waiting(vm).len(), EACH + EACH / 100);
    assert!((50..=QUEUE_PORTION).contains(&most), "{most}");
    assert!(vm.calls.load(Ordering::Relaxed) < 600);
}

/// The VM has one date for all of a letter's recipients in one queue: Bob's hides that of somebody
/// parked beside him, and "0" would be the last anybody asks.
#[tokio::test]
async fn a_parked_one_hidden_by_ours_is_known() {
    let vm = vm(vec![letter("hidden", ALICE, &[BOB, FORMER])]);
    let (done, listed) = cancel(vm).await;
    assert_eq!(
        (done.unwrap().parked, &*listed[0].to),
        (1, &[FORMER.into()][..])
    );
    let places = dues(&vm.state.lock().unwrap().queued[0]);
    assert!(
        places.len() == 1 && *places["local"] < *PARKED,
        "{places:?}"
    );
    let client = Client::new(vm, SECRET);
    // Bob has no room yet, which would be worth a notice of its own.
    vm.state.lock().unwrap().queued[0]["recipients"][BOB]["notifyDue"] =
        "2026-12-30T00:00:00Z".into();
    vm.state.lock().unwrap().turn(&[BOB]);
    assert_eq!(clear_parked(&client).await.unwrap(), 1);
    vm.state.lock().unwrap().turn(&[]);
    assert_eq!(waiting(vm), ["hidden"]);
    assert_eq!(clear_parked(&client).await.unwrap(), 0);
    assert!(waiting(vm).is_empty());
    let state = vm.state.lock().unwrap();
    assert_eq!((&*state.sent, state.notices.len()), (&[BOB.into()][..], 0));
}

/// Its writer has had the last notice, so there is no next one: the VM's word for that isn't a date long
/// ago, at which it would be looked for in vain and "none is parked" be said.
#[tokio::test]
async fn one_past_its_last_notice_is_parked_and_counted() {
    for never in NEVER {
        let mut late = letter("late", ALICE, &[BOB, FRIEND]);
        for who in [BOB, FRIEND] {
            late["recipients"][who]["notifyDue"] = never.into();
        }
        let vm = vm(vec![late, letter("out", ALICE, &[FRIEND])]);
        let (done, listed) = cancel(vm).await;
        let done = done.unwrap();
        assert_eq!((done.letters, done.parked, listed.len()), (2, 1, 2));
        assert!(is_parked(&vm.state.lock().unwrap().queued[0], FRIEND));
        let client = Client::new(vm, SECRET);
        assert_eq!(clear_parked(&client).await.unwrap(), 1, "{never}");
        vm.state.lock().unwrap().turn(&[]);
        assert_eq!(clear_parked(&client).await.unwrap(), 0);
        let state = vm.state.lock().unwrap();
        assert_eq!((state.queued.len(), &*state.sent), (0, &[BOB.into()][..]));
        assert!(state.notices.is_empty());
    }
}

/// The list of the restore before goes with it. What that one parked, and the copy of now still has,
/// is in the new one's: once, however often it is run.
#[tokio::test]
async fn what_an_earlier_restore_parked_is_listed_again() {
    let queued = [("mixed", FRIEND), ("hidden", FORMER), ("late", FRIEND)];
    let queued = queued.map(|(id, to)| letter(id, ALICE, &[BOB, to]));
    let vm = vm(queued.to_vec());
    cancel(vm).await.0.unwrap();
    // Bob got this one since, and it wasn't cleared before the copy was taken.
    vm.state.lock().unwrap().queued[2]["recipients"][BOB]["status"] = json!({"@type": "Completed"});
    // The least later that another restore can be, and one in the same microsecond of a later second.
    for at in [NOW + 1, NOW + 1 + 5_000_000_000_000] {
        let (done, listed) = cancel_at(vm, at).await;
        let ids: Vec<_> = listed
            .iter()
            .map(|l| (&*l.id, &*l.to[0], l.stays))
            .collect();
        let mut should = vec![("mixed", FRIEND, true), ("hidden", FORMER, true)];
        if at == NOW + 1 {
            should.push(("late", FRIEND, false));
        }
        assert_eq!(BTreeSet::from_iter(ids), BTreeSet::from_iter(should));
        assert_eq!(done.unwrap().parked, 2);
        let (done, listed) = cancel_at(vm, at).await;
        assert_eq!((done.unwrap().letters, listed.len()), (0, 0));
    }
    assert_eq!(waiting(vm), ["mixed", "hidden"]);
    assert!(vm.state.lock().unwrap().notices.is_empty());
}

/// By their place in the whole queue, one could be passed over while others leave it.
#[tokio::test]
async fn no_parked_letter_is_passed_over_in_a_busy_queue() {
    let mixed = (0..150).map(|n| letter(&format!("m{n}"), ALICE, &[BOB, FRIEND]));
    let vm = vm(mixed.collect());
    assert_eq!(cancel(vm).await.0.unwrap().parked, 150);
    {
        let mut state = vm.state.lock().unwrap();
        // Bob's room is enough for two of three.
        for (n, l) in state.queued.iter_mut().enumerate() {
            if n % 3 > 0 {
                l["recipients"][BOB]["status"] = json!({"@type": "Completed"});
            }
        }
        let new = |n| letter(&format!("n{n}"), ALICE, &[FRIEND]);
        state.queued.splice(..0, (0..250).map(new));
        state.busy = true;
    }
    let client = Client::new(vm, SECRET);
    vm.calls.store(0, Ordering::Relaxed);
    assert_eq!(clear_parked(&client).await.unwrap(), 50);
    let calls = vm.calls.load(Ordering::Relaxed);
    assert!(calls < 45, "{calls}: all is read only for a 0");
    let left = waiting(vm);
    assert_eq!(left.iter().filter(|id| id.starts_with('m')).count(), 50);
    assert!(left.iter().filter(|id| id.starts_with('n')).count() > 200);
}

/// What a crash can leave: a place in the queue without a letter.
#[tokio::test]
async fn an_entry_without_a_letter_is_nothing() {
    let client = says(|m, a| {
        let there = a["position"] == 0;
        let ids = json!({"ids": if there { vec!["ghost"] } else { vec![] }, "list": []});
        result(m, ids)
    });
    let list = |_| std::future::ready(Ok(()));
    let done = cancel_outside(&client, &all(), NOW, list).await.unwrap();
    assert_eq!(done, Cancelled::default());
}

/// Cut with some of a portion gone, and said again: each is listed before it is touched, and the end
/// is the same.
#[tokio::test]
async fn cut_short_the_next_run_makes_it_good() {
    for how in [Cut::Unsent, Cut::Unheard] {
        let out = (0..25).map(|n| letter(&format!("out{n}"), ALICE, &[FRIEND]));
        let mut queued: Vec<_> = out.collect();
        queued.push(letter("mixed", ALICE, &[BOB, FRIEND]));
        let vm = vm(queued);
        // Four calls to read them, two for each ten that go: this is the second ten.
        *vm.cut.lock().unwrap() = Some((7, how));
        let (first, mut listed) = cancel(vm).await;
        assert!(first.is_err() && (2..26).contains(&waiting(vm).len()));
        let (second, more) = cancel(vm).await;
        assert_eq!(second.unwrap().parked, 1);
        listed.extend(more);
        let ids: BTreeSet<&str> = listed.iter().map(|l| &*l.id).collect();
        assert_eq!(ids.len(), 26, "{how:?}");
        assert_eq!(waiting(vm), ["mixed"]);
    }
}

#[tokio::test]
async fn what_isnt_written_down_isnt_cancelled() {
    let vm = vm(vec![letter("out", ALICE, &[FRIEND])]);
    let client = Client::new(vm, SECRET);
    let no = |_| std::future::ready(Err(anyhow::anyhow!("the disk is full")));
    is_broken(
        cancel_outside(&client, &all(), NOW, no).await,
        "disk is full",
    );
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
    assert_eq!(listed.len(), 2);
    let tries = vm.state.lock().unwrap().asked.len();
    assert_eq!(tries, 5);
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
    // Always one more to cancel, or always as many ids as one answer can have and no letters.
    let endless = |ids: usize| {
        let calls = calls.clone();
        calls.store(0, Ordering::Relaxed);
        says(move |m, a| {
            let n = calls.fetch_add(1, Ordering::Relaxed);
            if n > 5500 {
                return result(m, json!({}));
            }
            let said = match m {
                "x:QueuedMessage/query" => {
                    json!({"ids": (0..ids).map(|i| format!("n{n}.{i}")).collect::<Vec<_>>()})
                }
                "x:QueuedMessage/get" if ids > 1 => json!({"list": []}),
                "x:QueuedMessage/get" => {
                    let id = a["ids"][0].as_str().unwrap();
                    let is_new = id == format!("n{}.0", n - 1);
                    let list = is_new.then(|| letter(id, ALICE, &[FRIEND]));
                    json!({"list": Vec::from_iter(list)})
                }
                _ => json!({"updated": a["update"]}),
            };
            result(m, said)
        })
    };
    let list = |_| std::future::ready(Ok(()));
    for ids in [1, 5000] {
        let (client, all) = (endless(ids), all());
        let mut run = Run::new(&client, Whom::Outside(&all, Stamp::of(NOW)), list);
        // Near its end already: ten thousand steps take most of a minute.
        run.steps = MAX_STEPS - 500;
        is_broken(run.until_done(TOP).await, "has no end");
        assert!(calls.load(Ordering::Relaxed) <= 5500);
    }

    // In a living queue places move, so what one answer can't tell isn't "none".
    let asked_for = AtomicUsize::new(0);
    let crowd = says(move |m, a| {
        // One answer's worth and the way to it, and it must have ended.
        if asked_for.fetch_add(1, Ordering::Relaxed) > 1000 {
            return result(m, json!({}));
        }
        let from = a["filter"]["dueIsGreaterThanOrEqual"].as_str();
        let ids = if from < Some(PARKED) { 0..5000 } else { 0..0 };
        let ids: Vec<_> = ids.map(|i| format!("c{i}")).collect();
        let asked = a["ids"].as_array().into_iter().flatten();
        let list = asked.map(|id| letter(id.as_str().unwrap(), ALICE, &[BOB]));
        result(m, json!({"ids": ids, "list": Vec::from_iter(list)}))
    });
    is_broken(clear_parked(&crowd).await, "too many letters due at once");

    // Slower than the clock, but every call in time.
    let never = |_| std::future::pending::<anyhow::Result<()>>();
    let began = tokio::time::Instant::now();
    let done = cancel_outside(&endless(1), &all(), NOW, never).await;
    is_broken(done, "the queue took over");
    assert!(began.elapsed().as_secs() <= 3600);

    let once = |to: Vec<String>| {
        says(move |m, _| {
            let to: Vec<&str> = to.iter().map(String::as_str).collect();
            let list = json!({"ids": ["i1"], "list": [letter("i1", ALICE, &to)]});
            result(m, list)
        })
    };
    let to = |n: usize| (0..n).map(|n| format!("{n}@x")).collect();
    let done = cancel_outside(&once(to(51)), &all(), NOW, list).await;
    is_broken(done, "more than may be");
    let done = cancel_outside(&once(to(50)), &all(), NOW, list).await;
    is_broken(done, "still wait");
    for ids in [vec!["i1"; 2], vec!["a b"]] {
        let client = says(move |m, _| result(m, json!({"ids": ids})));
        is_broken(cancel_outside(&client, &all(), NOW, list).await, "an id");
    }
    let many: Vec<_> = (0..5001).map(|n| format!("i{n}")).collect();
    let client = says(move |m, _| result(m, json!({"ids": many})));
    let done = cancel_outside(&client, &all(), NOW, list).await;
    is_broken(done, "more ids than asked for");

    for said in [
        json!({"id": "i1", "recipients": {FRIEND: {}}}),
        json!({"id": "i1", "recipients": [FRIEND]}),
        json!({"id": "i2", "recipients": {}}),
    ] {
        let client = says(move |m, _| {
            let list = json!({"ids": ["i1"], "list": [said.clone()]});
            result(m, list)
        });
        assert!(cancel_outside(&client, &all(), NOW, list).await.is_err());
    }
}

/// A portion that is cut short for its size leaves nothing to a later pass: that would be read twice.
#[tokio::test]
async fn long_letters_take_no_more_calls() {
    let mut calls = Vec::new();
    for long in [1, 80_000] {
        let to = "x".repeat(long) + "@elsewhere.example";
        let queued = (0..100).map(|i| letter(&format!("i{i}"), ALICE, &[&to]));
        let vm = vm(queued.collect());
        assert_eq!(cancel(vm).await.0.unwrap().letters, 100);
        calls.push(vm.calls.load(Ordering::Relaxed));
    }
    assert_eq!(calls[0], calls[1]);
}

/// What is kept of the guest's words at once, with what each takes beside its bytes: the longest
/// strings, and the most of the shortest.
#[tokio::test]
async fn a_portion_is_bounded_whatever_it_is_made_of() {
    for (long, count) in [(80_000, 1), (1, 50)] {
        let huge = says(move |m, a| {
            let ids: Vec<_> = (0..100).map(|i| format!("i{i}")).collect();
            let to: Vec<_> = (0..count)
                .map(|n| "x".repeat(long) + &format!("{n}@x"))
                .collect();
            let to: Vec<&str> = to.iter().map(String::as_str).collect();
            let asked = a["ids"].as_array().into_iter().flatten();
            let list = asked.map(|i| letter(i.as_str().unwrap(), ALICE, &to));
            let list: Vec<_> = list.collect();
            result(m, json!({"ids": ids, "list": list}))
        });
        let most = AtomicUsize::new(0);
        let list = |letters: Arc<Vec<OutsideLetter>>| {
            let to = letters.iter().flat_map(|l| &l.to);
            let takes = to
                .map(|a| a.capacity() + size_of::<String>())
                .sum::<usize>();
            most.fetch_max(takes, Ordering::Relaxed);
            std::future::ready(Err(anyhow::anyhow!("enough")))
        };
        is_broken(cancel_outside(&huge, &all(), NOW, list).await, "enough");
        let most = most.into_inner();
        assert!(most <= 3 << 20, "{most} of {long}");
    }
}
