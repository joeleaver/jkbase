//! What whoever opens a restored disk again has to know before and after [`crate::reconcile()`].

use crate::fake::{SECRET, Vm};
use crate::*;

fn wanted(id: &str, account_id: Option<&str>) -> Wanted {
    Wanted {
        id: format!("mb_{id}"),
        address: format!("{id}@a.example"),
        aliases: Vec::new(),
        quota_bytes: 1 << 20,
        access: Access::Open,
        account_id: account_id.map(str::to_string),
        deletion: 0,
        passwords: Vec::new(),
    }
}

/// The very ones that are then made again; and asking changes nothing.
#[tokio::test]
async fn who_is_missing_is_known_before_it_is_made() {
    let vm: &'static Vm = Box::leak(Box::default());
    let client = Client::new(vm, SECRET);
    let report = reconcile(&client, &[wanted("jo", None)], |_| None).await;
    let jo = report.applied[0].1.clone();
    let mut purged = wanted("old", Some("i9998"));
    purged.access = Access::Purge;
    let all = [
        wanted("jo", Some(&jo)),
        wanted("kim", Some("i9999")),
        wanted("new", None),
        purged,
    ];
    vm.state.lock().unwrap().asked.clear();
    assert_eq!(missing(&client, &all).await.unwrap(), ["mb_kim"]);
    assert!(vm.state.lock().unwrap().asked.is_empty());
    let report = reconcile(&client, &all, |_| None).await;
    assert_eq!(report.remade, ["mb_kim"]);
    assert!(missing(&client, &all).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_stranger_the_vm_wont_shut_is_counted() {
    let vm: &'static Vm = Box::leak(Box::default());
    let client = Client::new(vm, SECRET);
    reconcile(&client, &[wanted("jo", None)], |_| None).await;
    for (refuses, still_in) in [(Some("authenticate"), 1), (None, 0)] {
        vm.state.lock().unwrap().refuses = refuses;
        let report = reconcile(&client, &[], |_| None).await;
        assert_eq!((report.strangers, report.strangers_in), (1, still_in));
    }
}
