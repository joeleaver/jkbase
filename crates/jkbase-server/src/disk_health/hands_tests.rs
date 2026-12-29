use super::super::check::World;
use super::super::left::last_look;
use super::super::vms::OFF_FILE;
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

/// Nor does a restart get its lock then.
#[tokio::test]
async fn a_restart_gets_the_lock_of_that_vm_alone() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let platform = &host.planes.platform;
    let vms = vms_of(&host);
    let vm = vms.vm(APP).await.unwrap();
    let why = async || undisturbed_lock(platform, &vm).await.err();
    let lock = host.plat().await.vm_locks.try_lock(APP).unwrap();
    assert_eq!(why().await, Some("the VM is busy"));
    drop(lock);
    let deploys = host.plat().await.deploying.begin(APP);
    assert_eq!(why().await, Some("the VM is changing"));
    drop(deploys);
    let lock = undisturbed_lock(platform, &vm).await.unwrap();
    assert!(vms.is_where_it_was(&vm).await);
    drop(lock);
    host.plat().await.vm_incarnations.commit(APP);
    assert_eq!(why().await, Some("the VM is changing"));
}

/// Once for each verdict, and only if the guest hangs then, the check is on, and it is that VM.
#[tokio::test]
async fn the_last_look_before_a_restart_can_end_it() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &[]).await;
    let platform = &host.planes.platform;
    let why = async || last_look(platform, APP).await.err().unwrap();
    let checks = host.plat().await.disk_checks.clone();
    let n = host.plat().await.vm_incarnations.current(APP).unwrap();
    assert_eq!(why().await, "it isn't said to hang, or had its look");
    checks.leave_hung(APP, n + 1);
    assert_eq!(why().await, "the VM is changing");
    let off = host.dir.path().join(OFF_FILE);
    std::fs::write(&off, "").unwrap();
    checks.leave_hung(APP, n);
    assert_eq!(why().await, "the check is turned off, or nobody can say");
    std::fs::remove_file(&off).unwrap();
    assert!(!guest.was_asked("disk="));
    checks.leave_hung(APP, n);
    assert_eq!(why().await, "the disk isn't said to hang any more");
    assert!(guest.was_asked("disk="));
    assert_eq!(
        why().await,
        "it isn't said to hang, or had its look",
        "one look each"
    );
    assert!(!host.plat().await.vm_locks.is_taken(APP));
}
