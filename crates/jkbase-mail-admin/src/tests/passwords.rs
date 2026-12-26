//! App passwords: the VM has those the table lists, and no other.

use super::logic::{account, mailbox_id, once, settle, vm, wanted};
use crate::client::{Client, Error};
use crate::fake::{Cut, SECRET, Vm};
use crate::passwords::{
    EXPORT_LIFE, NewPassword, add_export_password, add_password, remove_password,
};
use crate::reconcile::{Access, Wanted};
use jkbase_common::mailbox::{APP_PASSWORD_PERMISSIONS, EXPORT_PERMISSIONS};
use serde_json::json;
use std::sync::atomic::Ordering;

const ANN: &str = "ann@shop.example";

fn id_of(vm: &Vm, n: u32) -> String {
    account(vm, n).unwrap()["id"].as_str().unwrap().into()
}

async fn made(vm: &'static Vm, n: u32, tag: &str) -> Result<NewPassword, Error> {
    let client = Client::new(vm, SECRET);
    add_password(&client, &mailbox_id(n), &id_of(vm, n), tag).await
}

fn lets_in(vm: &Vm, password: &NewPassword) -> bool {
    vm.state.lock().unwrap().lets_in(password.expose())
}

fn table(access: Access, tags: &[&str]) -> Vec<Wanted> {
    let mut w = wanted(1, ANN, &[], access);
    w.passwords = tags.iter().map(|t| t.to_string()).collect();
    vec![w]
}

async fn with_two() -> (&'static Vm, NewPassword, NewPassword) {
    let vm = vm();
    settle(vm, &table(Access::Open, &[]), &[]).await;
    let one = made(vm, 1, "pw-1").await.unwrap();
    let two = made(vm, 1, "pw-2").await.unwrap();
    (vm, one, two)
}

#[tokio::test]
async fn one_the_table_doesnt_list_is_destroyed() {
    let (vm, one, two) = with_two().await;
    let report = settle(vm, &table(Access::Open, &["pw-1", "pw-9"]), &[]).await;
    assert!(lets_in(vm, &one) && !lets_in(vm, &two));
    assert_eq!(report.shut, [mailbox_id(1)]);
    assert_eq!(report.lost, [(mailbox_id(1), "pw-9".to_string())]);
    // Its number is given out again; the tag tells them apart.
    let three = made(vm, 1, "pw-3").await.unwrap();
    settle(vm, &table(Access::Open, &["pw-1"]), &[]).await;
    assert!(lets_in(vm, &one) && !lets_in(vm, &three));
}

/// Wherever a run is cut: it says the way in is shut only when it is.
#[tokio::test]
async fn shut_is_said_only_once_it_is_so() {
    for access in [Access::Open, Access::Suspended, Access::Deleted] {
        for how in [Cut::Unsent, Cut::Unheard] {
            for at in 1.. {
                let (vm, one, two) = with_two().await;
                let table = table(access, &["pw-1"]);
                let report = once(vm, &table, Some((at, how)), &[]).await;
                let shut = !lets_in(vm, &two) && (access == Access::Open || !lets_in(vm, &one));
                assert!(shut || report.shut.is_empty(), "{access:?} {how:?} {at}");
                if vm.calls.load(Ordering::Relaxed) < at {
                    assert!(shut && report.shut == [mailbox_id(1)]);
                    break;
                }
                settle(vm, &table, &[]).await;
                assert_eq!(vm.state.lock().unwrap().tags(), ["pw-1"]);
            }
        }
    }
}

#[tokio::test]
async fn one_the_vm_wont_destroy_is_neither_shut_nor_applied() {
    let (vm, _, two) = with_two().await;
    vm.state.lock().unwrap().refuses = Some("remove-password");
    let report = once(vm, &table(Access::Open, &["pw-1"]), None, &[]).await;
    assert!(lets_in(vm, &two));
    assert!(report.shut.is_empty() && report.applied.is_empty());
    assert_eq!(report.refused.len(), 1, "{report:?}");
}

/// Something else about the mailbox is refused: that keeps nobody's way in open.
#[tokio::test]
async fn shut_doesnt_wait_for_what_else_is_refused() {
    let (vm, one, _) = with_two().await;
    let mut table = table(Access::Suspended, &["pw-1"]);
    table[0].aliases = vec!["ann@other.example".into()];
    vm.state.lock().unwrap().refuses = Some("other.example");
    let report = once(vm, &table, None, &[]).await;
    assert!(!lets_in(vm, &one));
    assert!(report.applied.is_empty() && !report.refused.is_empty());
    assert_eq!(report.shut, [mailbox_id(1)]);
}

#[tokio::test]
async fn a_password_is_made_only_in_the_mailboxs_own_account() {
    let vm = vm();
    let two = [
        wanted(1, ANN, &[], Access::Open),
        wanted(2, "bob@shop.example", &[], Access::Open),
    ];
    settle(vm, &two, &[]).await;
    let client = Client::new(vm, SECRET);
    let other = add_password(&client, &mailbox_id(1), &id_of(vm, 2), "pw-1").await;
    assert!(matches!(other, Err(Error::Refused(_))));
    let nobody = add_password(&client, &mailbox_id(1), "i9999", "pw-1").await;
    assert!(matches!(nobody, Err(Error::Refused(_))));
    assert!(vm.state.lock().unwrap().tags().is_empty());
}

#[tokio::test]
async fn it_may_do_what_the_list_says_and_nothing_else() {
    let (vm, one, _) = with_two().await;
    let state = vm.state.lock().unwrap();
    let new = &state.asked.last().unwrap().1["create"]["new"];
    assert_eq!(new["permissions"]["@type"], "Replace");
    let may = new["permissions"]["permissions"].as_object().unwrap();
    assert_eq!(
        may.len(),
        jkbase_common::mailbox::APP_PASSWORD_PERMISSIONS.len()
    );
    assert!(!may.contains_key("sysAppPasswordCreate"));
    assert_eq!(new["description"], "pw-2");
    assert!(!format!("{one:?}").contains(one.expose()));
}

/// The answer to a creation is lost: the tag finds what is there.
#[tokio::test]
async fn one_whose_answer_was_lost_can_be_taken_back() {
    let vm = vm();
    settle(vm, &table(Access::Open, &[]), &[]).await;
    vm.calls.store(0, Ordering::Relaxed);
    // First it looks whose the account is.
    *vm.cut.lock().unwrap() = Some((2, Cut::Unheard));
    assert!(matches!(made(vm, 1, "pw-1").await, Err(Error::Broken(_))));
    assert_eq!(vm.state.lock().unwrap().tags(), ["pw-1"]);
    let client = Client::new(vm, SECRET);
    for _ in 0..2 {
        remove_password(&client, &id_of(vm, 1), "pw-1")
            .await
            .unwrap();
        assert!(vm.state.lock().unwrap().tags().is_empty());
    }
}

/// Made by hand, without a description.
#[tokio::test]
async fn one_without_a_tag_is_destroyed() {
    let (vm, ..) = with_two().await;
    let id = id_of(vm, 1);
    let bare = json!({"description": ""});
    let made = vm.state.lock().unwrap().add_password(&id, &bare);
    made.unwrap();
    settle(vm, &table(Access::Open, &["pw-1", "pw-2"]), &[]).await;
    assert_eq!(vm.state.lock().unwrap().tags(), ["pw-1", "pw-2"]);
}

/// Each kind may do its own list and no more, and an export's ends by itself and works from the
/// host alone.
#[tokio::test]
async fn what_a_new_password_may_do() {
    let vm = vm();
    settle(vm, &table(Access::Open, &[]), &[]).await;
    let (client, account) = (Client::new(vm, SECRET), id_of(vm, 1));
    let before = chrono::Utc::now();
    made(vm, 1, "a phone's").await.unwrap();
    let export = add_export_password(&client, &mailbox_id(1), &account, "an export's").await;
    export.unwrap();
    let after = chrono::Utc::now();
    // Another's account gets none.
    let wrong = add_export_password(&client, &mailbox_id(2), &account, "no").await;
    assert!(matches!(wrong, Err(Error::Refused(_))));

    let state = vm.state.lock().unwrap();
    assert_eq!(state.passwords[&account].len(), 2);
    let tagged = |tag: &str| {
        let mut own = state.passwords[&account].values();
        own.find(|p| p["description"] == tag).unwrap()
    };
    for (tag, list) in [
        ("a phone's", APP_PASSWORD_PERMISSIONS),
        ("an export's", EXPORT_PERMISSIONS),
    ] {
        let may: serde_json::Map<_, _> =
            list.iter().map(|p| (p.to_string(), true.into())).collect();
        let expected = json!({"@type": "Replace", "permissions": may});
        assert_eq!(tagged(tag)["permissions"], expected, "{tag}");
    }
    let export = tagged("an export's");
    assert_eq!(export["allowedIps"], json!({"172.16.0.1": true}));
    let until = export["expiresAt"].as_str().unwrap();
    let until = chrono::DateTime::parse_from_rfc3339(until).unwrap();
    // To the second, cut off.
    let second = chrono::TimeDelta::seconds(1);
    assert!(until > before + EXPORT_LIFE - second && until <= after + EXPORT_LIFE);
}
