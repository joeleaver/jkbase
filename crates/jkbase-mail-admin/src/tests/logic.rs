//! What a run does to the accounts, and in which order.

use crate::client::Client;
use crate::fake::{Cut, SECRET, Vm};
use crate::in_use::{InUse, in_use};
use crate::reconcile::{Access, Report, Usage, Wanted, reconcile, vm_quota};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

/// The deletion of every mailbox that is deleted, if a test doesn't say otherwise.
pub(super) const DELETION: u64 = 100;

pub(super) fn mailbox_id(n: u32) -> String {
    format!("mb-{n:032x}")
}

pub(super) fn wanted(n: u32, address: &str, aliases: &[&str], access: Access) -> Wanted {
    Wanted {
        id: mailbox_id(n),
        address: address.into(),
        aliases: aliases.iter().map(|a| a.to_string()).collect(),
        quota_bytes: 10 << 20,
        access,
        account_id: None,
        passwords: Vec::new(),
        deletion: match access {
            Access::Deleted | Access::Purge => DELETION,
            _ => 0,
        },
    }
}

pub(super) fn vm() -> &'static Vm {
    Box::leak(Box::new(Vm::new()))
}

/// One run; `purged` are those the host has on record as purged, for [`DELETION`].
pub(super) async fn once(
    vm: &'static Vm,
    table: &[Wanted],
    cut: Option<(usize, Cut)>,
    purged: &[u32],
) -> Report {
    vm.calls.store(0, Ordering::Relaxed);
    *vm.cut.lock().unwrap() = cut;
    let was_purged = |id: &str| {
        let mut purged = purged.iter();
        purged.any(|n| mailbox_id(*n) == id).then_some(DELETION)
    };
    reconcile(&Client::new(vm, SECRET), table, was_purged).await
}

/// A run that gets to its end, and another that finds nothing left to do.
pub(super) async fn settle(vm: &'static Vm, table: &[Wanted], purged: &[u32]) -> Report {
    let first = once(vm, table, None, purged).await;
    assert!(first.broken.is_none(), "{first:?}");
    let again = once(vm, table, None, purged).await;
    assert!(again.broken.is_none() && again.changes == 0, "{again:?}");
    first
}

pub(super) fn account(vm: &Vm, n: u32) -> Option<Value> {
    let tag = format!("jkbase {}", mailbox_id(n));
    let state = vm.state.lock().unwrap();
    let mut all = state.accounts.values();
    let says = |a: &&Value| {
        a["description"]
            .as_str()
            .is_some_and(|d| d.starts_with(&tag))
    };
    all.find(says).cloned()
}

/// Changes the account of mailbox `n` behind the host's back.
pub(super) fn edit(vm: &Vm, n: u32, fields: Value) {
    let id = account(vm, n).unwrap()["id"].as_str().unwrap().to_string();
    let mut state = vm.state.lock().unwrap();
    let account = state.accounts.get_mut(&id).unwrap();
    for (k, v) in fields.as_object().unwrap() {
        account[k] = v.clone();
    }
}

pub(super) fn without(account: &Value) -> Vec<&str> {
    let off = account["permissions"]["disabledPermissions"].as_object();
    off.into_iter().flatten().map(|(p, _)| p.as_str()).collect()
}

fn before() -> Vec<Wanted> {
    vec![
        wanted(
            1,
            "alice@a.example",
            &["al@a.example", "al@b.example"],
            Access::Open,
        ),
        wanted(2, "bob@a.example", &[], Access::Suspended),
        wanted(3, "carol@a.example", &["c@a.example"], Access::Open),
        wanted(4, "dave@c.example", &[], Access::Open),
        wanted(5, "erin@a.example", &[], Access::Open),
    ]
}

/// Two swap their addresses, aliases move, one is suspended, one opened, one deleted, one purged
/// with its domain, and one is new on a new domain.
fn after() -> Vec<Wanted> {
    vec![
        wanted(1, "bob@a.example", &[], Access::Suspended),
        wanted(2, "alice@a.example", &["al@a.example"], Access::Open),
        wanted(3, "carol@a.example", &["c@a.example"], Access::Deleted),
        wanted(4, "dave@c.example", &[], Access::Purge),
        wanted(5, "erin@a.example", &["al@b.example"], Access::Open),
        wanted(6, "frank@d.example", &[], Access::Open),
    ]
}

#[tokio::test]
async fn a_run_cut_at_any_call_is_made_good_by_the_next() {
    let whole = vm();
    settle(whole, &before(), &[]).await;
    let start = whole.state.lock().unwrap().clone();
    let report = settle(whole, &after(), &[]).await;
    assert_eq!(report.gone, [mailbox_id(4)]);
    assert!(report.refused.is_empty() && report.remade.is_empty());
    let end = whole.state.lock().unwrap().plain();
    let addresses: Vec<&str> = end.keys().map(String::as_str).collect();
    let should = [
        "a.example",
        "alice@a.example",
        "b.example",
        "bob@a.example",
        "carol@a.example",
        "d.example",
        "erin@a.example",
        "frank@d.example",
        "host@jkbase.internal",
        "jkbase.internal",
        "probe@jkbase.internal",
    ];
    assert_eq!(addresses, should);
    assert_eq!(end["erin@a.example"]["aliases"], json!(["al@b.example"]));
    let quota = &end["erin@a.example"]["quotas"];
    assert_eq!(*quota, json!({"maxDiskQuota": vm_quota(10 << 20)}));

    for how in [Cut::Unsent, Cut::Unheard] {
        for at in 1.. {
            let vm = vm();
            *vm.state.lock().unwrap() = start.clone();
            let cut = once(vm, &after(), Some((at, how)), &[]).await;
            if cut.broken.is_none() {
                assert!(at > 15, "that was no whole run");
                break;
            }
            // What it says of an unfinished run holds as well.
            for (id, account) in &cut.applied {
                let state = vm.state.lock().unwrap();
                let tag = format!("jkbase {id}");
                let says = state.accounts[account]["description"].as_str().unwrap();
                assert!(says.starts_with(&tag), "{how:?} {at}");
            }
            assert!(cut.gone.is_empty() || account(vm, 4).is_none());
            let next = settle(vm, &after(), &[]).await;
            assert!(next.refused.is_empty(), "{how:?} {at}: {next:?}");
            assert_eq!(next.gone, [mailbox_id(4)], "{how:?} {at}");
            let state = vm.state.lock().unwrap();
            assert_eq!(state.plain(), end, "{how:?} {at}");
            // Never another's account than the one whose time was up.
            for (id, was) in &start.accounts {
                let purged = was["name"] == "dave";
                assert_eq!(state.accounts.contains_key(id), !purged, "{how:?} {at}");
            }
        }
    }
}

/// Nobody keeps their sign-in because something else takes long or fails.
#[tokio::test]
async fn closing_comes_first() {
    let vm = vm();
    settle(vm, &before(), &[]).await;
    vm.state.lock().unwrap().asked.clear();
    let mut table = after();
    table.push(wanted(7, "new@e.example", &[], Access::Open));
    settle(vm, &table, &[]).await;
    let asked = vm.state.lock().unwrap().asked.clone();
    for (_, change) in &asked[..3] {
        let mut fields = change["update"].as_object().expect("an update").values();
        let fields = fields.next().unwrap();
        assert!(without(fields).contains(&"authenticate"), "{change}");
    }
}

#[tokio::test]
async fn an_unknown_account_is_closed_and_only_a_purged_one_destroyed() {
    let vm = vm();
    let mut table = before();
    settle(vm, &table, &[]).await;
    // An older table: it knows neither 3 nor 4.
    table.retain(|w| ![mailbox_id(3), mailbox_id(4)].contains(&w.id));
    // On record as purged, but 4 itself never heard of that deletion: it stays too.
    let report = settle(vm, &table, &[4]).await;
    assert_eq!(report.strangers, 2);
    for (mark, stays) in [("undeleted 100", 2), ("deleted 99", 2), ("deleted 100", 1)] {
        edit(
            vm,
            4,
            json!({"description": format!("jkbase {} {mark}", mailbox_id(4))}),
        );
        let report = settle(vm, &table, &[4]).await;
        assert_eq!(report.strangers, stays, "{mark}");
    }
    assert!(account(vm, 4).is_none());
    assert_eq!(without(&account(vm, 3).unwrap()), ["authenticate"]);
    // Its address isn't free, for a new mailbox either: who has it is told, the others go on.
    table.push(wanted(8, "carol@a.example", &[], Access::Open));
    let report = settle(vm, &table, &[4]).await;
    assert_eq!(report.applied.len(), 3);
    assert_eq!(report.refused[0].0, mailbox_id(8));
    assert!(account(vm, 3).is_some());
    // One without a name for its mailbox is kept, whatever the host has on record.
    edit(vm, 3, json!({"description": "my own", "name": "mallory"}));
    let purged: Vec<u32> = (0..20).collect();
    let report = settle(vm, &table, &purged).await;
    assert_eq!((report.strangers, report.applied.len()), (1, 4));
    let kept = &vm.state.lock().unwrap().plain()["mallory@a.example"];
    assert_eq!(without(kept), ["authenticate"]);
}

/// The record of a purge says nothing about a mailbox the table still has.
#[tokio::test]
async fn a_mailbox_in_the_table_is_no_purged_one() {
    let vm = vm();
    settle(vm, &before(), &[]).await;
    // Its twin: the same description, so one of the two is a stranger.
    let twin = account(vm, 5).unwrap();
    let mut fields = twin.clone();
    fields["name"] = "twin".into();
    vm.state.lock().unwrap().add_account(fields).unwrap();
    let report = settle(vm, &before(), &[1, 2, 3, 4, 5]).await;
    assert_eq!(report.strangers, 1);
    assert_eq!(vm.state.lock().unwrap().accounts.len(), 2 + 6);
}

#[tokio::test]
async fn gone_is_only_what_is_looked_for_and_not_found() {
    let vm = vm();
    settle(vm, &before(), &[]).await;
    vm.state.lock().unwrap().lies = true;
    let report = once(vm, &after(), None, &[]).await;
    assert!(report.broken.is_none() && report.gone.is_empty());
    assert_eq!(report.refused[0].0, mailbox_id(4));
}

#[tokio::test]
async fn what_is_not_ours_to_change_stays_as_it_is() {
    let vm = vm();
    settle(vm, &before(), &[]).await;
    edit(
        vm,
        4,
        json!({"quotas": {}, "permissions": {"@type": "Replace"}}),
    );
    let was = account(vm, 4);
    let mut table = before();
    table[3].access = Access::Leave;
    let report = settle(vm, &table, &[4]).await;
    assert_eq!(account(vm, 4), was);
    assert!(!report.applied.iter().any(|(id, _)| *id == mailbox_id(4)));
}

#[tokio::test]
async fn one_that_is_refused_holds_up_no_other() {
    let vm = vm();
    vm.state.lock().unwrap().refuses = Some("carol");
    let report = settle(vm, &before(), &[]).await;
    assert_eq!(report.applied.len(), 4);
    let should = (mailbox_id(3), "x:Account/set: forbidden".to_string());
    assert_eq!(report.refused, [should]);
    // Nor a domain that can't be made.
    let vm = self::vm();
    vm.state.lock().unwrap().refuses = Some("c.example");
    let report = settle(vm, &before(), &[]).await;
    assert_eq!((report.applied.len(), report.refused.len()), (4, 1));
}

/// Whose an account is: by its description, then its id, then its address.
#[tokio::test]
async fn an_account_is_found_again_by_what_proves_most() {
    let vm = vm();
    let first = settle(vm, &before(), &[]).await;
    let mut table = before();
    for (w, (_, account)) in table.iter_mut().zip(&first.applied) {
        w.account_id = Some(account.clone());
    }
    let end = vm.state.lock().unwrap().plain();
    // Known by the id, though it has another address; and by the address.
    edit(vm, 1, json!({"description": null, "name": "x"}));
    edit(vm, 5, json!({"description": null}));
    table[4].account_id = None;
    let report = settle(vm, &table, &[]).await;
    assert_eq!(report.strangers, 0);
    assert_eq!(vm.state.lock().unwrap().plain(), end);
    // Gone: made again, and said so, as its mail is gone with it.
    let id = account(vm, 1).unwrap()["id"].as_str().unwrap().to_string();
    vm.state.lock().unwrap().accounts.remove(&id);
    let report = settle(vm, &table, &[]).await;
    assert_eq!(report.remade, [mailbox_id(1)]);
}

#[tokio::test]
async fn a_server_without_the_hosts_account_is_none_of_ours() {
    let vm = vm();
    vm.state.lock().unwrap().accounts.clear();
    let report = once(vm, &before(), None, &[]).await;
    assert!(report.broken.is_some());
    assert!(vm.state.lock().unwrap().asked.is_empty());
}

#[tokio::test]
async fn more_than_one_page_and_batch() {
    let vm = vm();
    let table: Vec<Wanted> = (0..130)
        .map(|n| wanted(n, &format!("user{n}@a.example"), &[], Access::Open))
        .collect();
    let report = settle(vm, &table, &[]).await;
    assert_eq!(report.applied.len(), 130);
    let again = once(vm, &table, None, &[]).await;
    assert_eq!((again.strangers, again.usage.len()), (0, 130));
}

#[tokio::test]
async fn use_is_counted_by_whose_the_address_is() {
    let vm = vm();
    settle(vm, &before(), &[]).await;
    edit(vm, 1, json!({"usedDiskQuota": 700}));
    let to = |id: &str, size: u64, to: &[&str]| {
        let to: serde_json::Map<_, _> = to.iter().map(|a| (a.to_string(), json!({}))).collect();
        json!({"id": id, "size": size, "recipients": to})
    };
    vm.state.lock().unwrap().queued = vec![
        to("a", 10, &["alice@a.example", "friend@elsewhere.example"]),
        to("b", 200, &["AL@b.example", "bob@a.example"]),
        to("c", 3000, &["alice+shop@a.example"]),
        to("d", u64::MAX, &["erin@a.example"]),
        to("e", u64::MAX, &["erin@a.example", "nonsense"]),
    ];
    let mut usage = settle(vm, &before(), &[]).await.usage;
    usage.sort_by(|a, b| a.id.cmp(&b.id));
    let should = [(700, 3210), (0, 200), (0, 0), (0, 0), (0, u64::MAX)];
    let should: Vec<Usage> = (1..)
        .zip(should)
        .map(|(n, (used_bytes, queued_bytes))| Usage {
            id: mailbox_id(n),
            used_bytes,
            queued_bytes,
        })
        .collect();
    assert_eq!(usage, should);
}

/// Before a letter: how much the mailbox holds, only if its address leads to its own open account.
#[tokio::test]
async fn one_mailbox_is_asked_for_by_its_own_account() {
    let vm = vm();
    settle(vm, &before(), &[]).await;
    edit(vm, 1, json!({"usedDiskQuota": 700}));
    vm.state.lock().unwrap().queued = vec![
        json!({"id": "a", "size": 10, "recipients": {"alice+x@a.example": {}}}),
        json!({"id": "b", "size": 200, "recipients": {"al@b.example": {}, "bob@a.example": {}}}),
    ];
    let id = |n| account(vm, n).unwrap()["id"].as_str().unwrap().to_string();
    let ask = async |n: u32, account: &str, address: &str, aliases: &[&str]| {
        let aliases: Vec<String> = aliases.iter().map(|a| a.to_string()).collect();
        let client = Client::new(vm, SECRET);
        in_use(&client, &mailbox_id(n), account, address, &aliases).await
    };
    let bytes = |used, queued| InUse::Bytes { used, queued };
    let (alice, bob) = (id(1), id(2));
    let al = ["al@a.example", "al@b.example"];
    let said = ask(1, &alice, "alice@a.example", &al).await.unwrap();
    assert_eq!(said, bytes(700, 210));
    // Nobody signs in to a suspended one, and it takes mail.
    let said = ask(2, &bob, "bob@a.example", &[]).await.unwrap();
    assert_eq!(said, bytes(0, 200));

    // Another's account, none, or its own at another address: the letter would go elsewhere.
    for (account, address) in [
        (&*bob, "alice@a.example"),
        ("i9999", "alice@a.example"),
        (&*alice, "al@a.example"),
        (&*alice, "alice@b.example"),
    ] {
        let said = ask(1, account, address, &[]).await.unwrap();
        assert_eq!(said, InUse::Missing, "{account} {address}");
    }

    let mut table = before();
    table[0].access = Access::Deleted;
    table[0].deletion = DELETION;
    settle(vm, &table, &[]).await;
    let said = ask(1, &alice, "alice@a.example", &al).await.unwrap();
    assert_eq!(said, InUse::Closed);
    // An answer that is lost isn't taken for one.
    let next = vm.calls.load(Ordering::Relaxed) + 2;
    *vm.cut.lock().unwrap() = Some((next, Cut::Unheard));
    assert!(ask(2, &bob, "bob@a.example", &[]).await.is_err());
}
