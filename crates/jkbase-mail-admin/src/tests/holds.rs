//! What a server holds before its upgrade, and after.

use super::logic::{settle, vm, wanted};
use crate::client::Client;
use crate::fake::{SECRET, Vm};
use crate::holds::{Holds, holds};
use crate::reconcile::Access;
use jkbase_common::mailbox::PROBE_ADDRESS;
use serde_json::json;

async fn ask(vm: &'static Vm) -> Holds {
    holds(&Client::new(vm, SECRET)).await.unwrap()
}

fn used(vm: &Vm, address: &str, bytes: u64) {
    let mut state = vm.state.lock().unwrap();
    let id = state.account_at(address).unwrap();
    state.accounts.get_mut(&id).unwrap()["usedDiskQuota"] = json!(bytes);
}

#[tokio::test]
async fn all_accounts_and_their_mail_have_to_be_there() {
    let vm = vm();
    let (ann, bo) = ("ann@shop.example", "bo@shop.example");
    let two = [(1, ann), (2, bo)].map(|(n, a)| wanted(n, a, &[], Access::Open));
    settle(vm, &two, &[]).await;
    used(vm, ann, 1000);
    used(vm, PROBE_ADDRESS, 900);
    let before = ask(vm).await;
    assert_eq!(before.differs(&ask(vm).await), None);
    // The probe's letter is gone, and one was on its way.
    used(vm, PROBE_ADDRESS, 500);
    used(vm, bo, 300);
    assert_eq!(before.differs(&ask(vm).await), None);
    for wrong in [0, 999, 1001 + (64 << 20), u64::MAX] {
        used(vm, ann, wrong);
        assert!(before.differs(&ask(vm).await).is_some(), "{wrong}");
    }
    used(vm, ann, 1000);
    let id = vm.state.lock().unwrap().account_at(bo).unwrap();
    let account = {
        let mut state = vm.state.lock().unwrap();
        let account = state.accounts.get_mut(&id).unwrap();
        let before = account.clone();
        account["description"] = json!("somebody else's");
        before
    };
    assert!(before.differs(&ask(vm).await).is_some(), "another's");
    vm.state.lock().unwrap().accounts.remove(&id);
    let less = ask(vm).await;
    assert!(before.differs(&less).unwrap().contains("accounts"));
    assert!(less.differs(&before).is_some(), "one too many");
    vm.state.lock().unwrap().accounts.insert(id, account);
    assert_eq!(before.differs(&ask(vm).await), None);
    assert!(
        before.differs(&Holds::default()).is_some(),
        "an empty store"
    );
    vm.state.lock().unwrap().domains.clear();
    assert!(before.differs(&ask(vm).await).is_some());
}
