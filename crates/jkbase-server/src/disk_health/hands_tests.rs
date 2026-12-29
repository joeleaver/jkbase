use super::super::check::World;
use super::super::vms::tests::vms_of;
use super::*;
use crate::vm_test_host::Host;

const APP: &str = "vmops-a";

/// Neither step waits for whoever has the VM, nor touches one that isn't the one that was looked at.
#[tokio::test]
async fn a_vm_in_somebodys_hands_or_another_one_isnt_touched() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &[]).await;
    let hands = Arc::new(vms_of(&host)).hands(APP, "/nonexistent".into());
    let vm = hands.vms.vm(APP).await.unwrap();
    let untouched = async |why: &str| {
        for did in [
            hands.pause_and_resume(&vm).await,
            hands.off_the_copy(&vm).await,
        ] {
            let Did::Not(said) = did else {
                panic!("{why}: a step");
            };
            assert!(said.contains(why), "{said}");
        }
    };
    let lock = host.plat().await.vm_locks.try_lock(APP).unwrap();
    untouched("busy").await;
    drop(lock);
    let deploys = host.plat().await.deploying.begin(APP);
    untouched("changing").await;
    drop(deploys);
    host.plat().await.vm_incarnations.commit(APP);
    untouched("changing").await;
    assert!(!guest.was_asked("PATCH"));
    // Nor did it cost a step of the day's.
    assert_eq!(hands.ledger.refuses(APP, &vm.fc, unix_now()), None);
    assert!(!host.plat().await.vm_locks.is_taken(APP));
}
