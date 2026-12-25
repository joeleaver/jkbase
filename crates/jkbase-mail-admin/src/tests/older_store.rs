//! A store put back from an older copy, which lists deletions that were undone since: nothing it can
//! say destroys the mail.

use super::logic::{account, edit, mailbox_id, once, settle, vm, wanted, without};
use crate::fake::{Cut, Vm};
use crate::reconcile::{Access, Wanted};
use serde_json::json;

const WHY: &str = "deleted, but its account knows better";

fn table(access: Access, deletion: u64) -> Vec<Wanted> {
    let mut jo = wanted(1, "jo@a.example", &["j@a.example"], access);
    jo.deletion = deletion;
    vec![jo, wanted(2, "mo@a.example", &[], Access::Open)]
}

fn says(vm: &Vm) -> String {
    let account = account(vm, 1).expect("its account");
    let said = account["description"].as_str().unwrap();
    let id = format!("jkbase {}", mailbox_id(1));
    said.strip_prefix(&id).unwrap().trim().into()
}

/// The table deletes it with `deletion`, before it is due and after, and it stays.
async fn stays(vm: &'static Vm, deletion: u64) {
    let mark = says(vm);
    for access in [Access::Deleted, Access::Purge, Access::Purge] {
        // It may think it was purged, too.
        let report = settle(vm, &table(access, deletion), &[1]).await;
        assert!(report.gone.is_empty(), "{report:?}");
        assert_eq!(report.refused, [(mailbox_id(1), WHY.to_string())]);
        assert!(!report.applied.iter().any(|(id, _)| *id == mailbox_id(1)));
        assert!(without(&account(vm, 1).unwrap()).contains(&"authenticate"));
        assert_eq!(says(vm), mark, "it remembers");
    }
}

#[tokio::test]
async fn an_undone_deletion_is_never_over() {
    let vm = vm();
    settle(vm, &table(Access::Open, 0), &[]).await;
    assert_eq!(says(vm), "");
    settle(vm, &table(Access::Deleted, 5), &[]).await;
    assert_eq!(says(vm), "deleted 5");
    assert_eq!(without(&account(vm, 1).unwrap()).len(), 3);
    settle(vm, &table(Access::Open, 5), &[]).await;
    assert_eq!(says(vm), "undeleted 5");
    assert!(without(&account(vm, 1).unwrap()).is_empty());
    stays(vm, 5).await;
    stays(vm, 4).await;
    // From before the first deletion: it opens, and what the account knows isn't lost.
    settle(vm, &table(Access::Open, 0), &[]).await;
    assert_eq!(says(vm), "undeleted 5");
    stays(vm, 5).await;
    // A new deletion is one, and goes all the way.
    settle(vm, &table(Access::Deleted, 6), &[]).await;
    assert_eq!(says(vm), "deleted 6");
    let report = settle(vm, &table(Access::Purge, 6), &[]).await;
    assert_eq!(report.gone, [mailbox_id(1)]);
    assert!(account(vm, 1).is_none());
}

/// It stays, and if the VM won't take its sign-in away either, that is said too.
#[tokio::test]
async fn one_that_stays_and_can_still_sign_in_is_reported() {
    let vm = vm();
    settle(vm, &table(Access::Open, 5), &[]).await;
    vm.state.lock().unwrap().refuses = Some("authenticate");
    let report = settle(vm, &table(Access::Deleted, 5), &[]).await;
    let refused = "x:Account/set: forbidden".to_string();
    let should = [WHY.to_string(), refused].map(|why| (mailbox_id(1), why));
    assert_eq!(report.refused, should);
    assert!(without(&account(vm, 1).unwrap()).is_empty());
}

/// Both while the VM was away: the first it hears of the deletion is that it was undone.
#[tokio::test]
async fn one_undone_before_the_vm_heard_of_it() {
    let vm = vm();
    settle(vm, &table(Access::Open, 0), &[]).await;
    settle(vm, &table(Access::Open, 5), &[]).await;
    stays(vm, 5).await;
}

/// The VM knows a later deletion than the store: between the two it was undone.
#[tokio::test]
async fn a_later_deletion_is_not_the_one_that_is_over() {
    let vm = vm();
    settle(vm, &table(Access::Deleted, 8), &[]).await;
    stays(vm, 5).await;
    assert_eq!(without(&account(vm, 1).unwrap()).len(), 3, "still closed");
    // An older store that has it open opens it; then the newer one is back after all.
    settle(vm, &table(Access::Open, 5), &[]).await;
    assert_eq!(says(vm), "undeleted 8");
    stays(vm, 8).await;
}

/// The VM was away for the whole time.
#[tokio::test]
async fn one_that_hears_of_it_when_it_is_over() {
    for known in [0, 5] {
        let vm = vm();
        settle(vm, &table(Access::Open, known), &[]).await;
        let report = settle(vm, &table(Access::Purge, 9), &[]).await;
        assert_eq!(report.gone, [mailbox_id(1)]);
        assert!(account(vm, 1).is_none());
    }
}

/// With its description its mark is lost, so nothing says that the deletion still stands.
#[tokio::test]
async fn one_without_a_mark_that_can_be_read() {
    let garbled = format!("jkbase {} gone 5", mailbox_id(1));
    for description in [json!(null), json!("jo"), json!(garbled)] {
        let vm = vm();
        settle(vm, &table(Access::Open, 5), &[]).await;
        edit(vm, 1, json!({"description": description}));
        for access in [Access::Deleted, Access::Purge] {
            let report = settle(vm, &table(access, 9), &[1]).await;
            assert!(report.gone.is_empty(), "{report:?}");
            assert_eq!(report.refused, [(mailbox_id(1), WHY.to_string())]);
        }
        let there = vm.state.lock().unwrap().plain();
        assert!(there.contains_key("jo@a.example"), "{description}");
    }
}

/// What can't be done for a mailbox that came back doesn't keep the account from knowing it.
#[tokio::test]
async fn the_undelete_is_known_whatever_else_fails() {
    let vm = vm();
    settle(vm, &table(Access::Deleted, 5), &[]).await;
    let mut back = table(Access::Open, 5);
    back[0].aliases.push("j@b.example".into());
    vm.state.lock().unwrap().refuses = Some("b.example");
    let report = settle(vm, &back, &[]).await;
    assert_eq!(report.refused.len(), 1, "{report:?}");
    vm.state.lock().unwrap().refuses = None;
    stays(vm, 5).await;
}

/// A mark that couldn't be written destroys nothing, and what the account says is asked again right
/// before.
#[tokio::test]
async fn nothing_goes_without_its_mark() {
    let vm = vm();
    settle(vm, &table(Access::Open, 0), &[]).await;
    vm.state.lock().unwrap().refuses = Some("deleted 5");
    let report = settle(vm, &table(Access::Purge, 5), &[]).await;
    assert!(report.gone.is_empty() && account(vm, 1).is_some());
    let why = "its account doesn't carry this deletion".to_string();
    assert_eq!(report.refused, [(mailbox_id(1), why)]);
}

/// Cut at each call of the undelete's run, then the older store: either the run got as far as the
/// mark, or nothing that the store said since has reached the VM.
#[tokio::test]
async fn an_undelete_cut_short_at_any_call() {
    for how in [Cut::Unsent, Cut::Unheard] {
        let mut kept = 0;
        for at in 1.. {
            let vm = vm();
            settle(vm, &table(Access::Deleted, 5), &[]).await;
            let cut = once(vm, &table(Access::Open, 5), Some((at, how)), &[]).await;
            let opened = without(&account(vm, 1).unwrap()).is_empty();
            if says(vm) == "undeleted 5" {
                kept += 1;
                stays(vm, 5).await;
            } else {
                assert!(!opened, "{how:?} {at}: in use, and not marked");
            }
            if cut.broken.is_none() {
                break;
            }
        }
        assert!(kept > 2, "{how:?}");
    }
}
