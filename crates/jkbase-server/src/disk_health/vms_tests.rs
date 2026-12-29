use super::super::check::{Before, check};
use super::super::judge::{Verdict, Why};
use super::*;
use crate::vm_lock::lock_vm;
use crate::vm_test_host::Host;
use jkbase_common::mailbox::MAIL_VM_SHARE_MIB;
use jkbase_control::store::{MailboxPlane, PlaneEnable, PlaneStep};

const APP: &str = "vmops-a";

pub(in crate::disk_health) fn vms_of(host: &Host) -> Vms {
    Vms::new(
        host.planes.platform.clone(),
        HostDisk::with(host.dir.path(), |_| Ok(())),
    )
}

#[tokio::test]
async fn a_vm_at_rest_is_asked_at_its_own_address() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &[]).await;
    let vms = vms_of(&host);
    assert_eq!(vms.running().await.unwrap().len(), 1);
    let vm = vms.vm(APP).await.unwrap();
    assert!(vms.is_same(&vm).await && vms.is_unchanged(&vm).await == Some(true));
    // The stand-in's empty body isn't an agent's.
    assert_eq!(vms.ask(&vm, 41).await, Answer::Odd);
    assert!(guest.was_asked("/_jkbase/health?disk=41 "));
    // It is off the VM's bill, both ways.
    let own = host.plat().await.own_traffic.take();
    assert!(
        own.len() == 1 && own[APP].0 > 0 && own[APP].1 > 0,
        "{own:?}"
    );
    // Another VM by the same name.
    host.plat().await.vm_incarnations.commit(APP);
    assert!(!vms.is_same(&vm).await && vms.is_unchanged(&vm).await == Some(false));
}

/// Asleep, on its way there or back, moved, deployed, being stopped: nobody asks it, and an answer that
/// came before counts for nothing.
#[tokio::test]
async fn a_vm_in_somebodys_hands_is_left_alone() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let vms = vms_of(&host);
    let vm = vms.vm(APP).await.unwrap();
    let left_alone = async |why: &str| {
        assert_eq!(vms.vm(APP).await.err(), Some(NotNow::Changes), "{why}");
        assert!(!vms.is_same(&vm).await, "{why}");
    };
    let at_rest = async |after: &str| assert!(vms.is_same(&vm).await, "{after}");

    let lock = lock_vm(&host.planes.platform, APP, READ_WAIT).await;
    left_alone("locked").await;
    drop(lock);
    at_rest("the lock").await;

    // Unless it only looks, as at a mail VM's fence.
    let locks = host.plat().await.vm_locks.clone();
    let look = locks.try_look(APP).unwrap();
    at_rest("a look").await;
    drop(look);

    let deploys = host.plat().await.deploying.begin(APP);
    left_alone("deployed").await;
    drop(deploys);
    at_rest("the deploy").await;

    host.plat().await.closing = true;
    left_alone("the server ends").await;
    host.plat().await.closing = false;

    host.plat().await.fc_stopping.insert(APP.into(), vm.fc);
    left_alone("being stopped").await;
    host.plat().await.fc_stopping.clear();
    at_rest("all of it").await;

    let slot = host.plat().await.vm_states.remove(APP).unwrap();
    left_alone("not running").await;
    assert!(vms.running().await.unwrap().is_empty());
    host.plat().await.vm_states.insert(APP.into(), slot);
    at_rest("that").await;

    host.plat().await.disk_tokens.clear();
    left_alone("without a disk").await;
    assert!(vms.running().await.unwrap().is_empty());
}

/// A sleep looks whether anybody wants the VM. The check doesn't, and holds nothing while it waits.
#[tokio::test]
async fn a_question_keeps_no_vm_awake_and_holds_no_lock() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &["disk="]).await;
    let vms = Arc::new(vms_of(&host));
    let sleeps = host.plat().await.sleeps.begin(APP).unwrap();
    let asks = {
        let vms = vms.clone();
        tokio::spawn(async move {
            let vm = vms.vm(APP).await.unwrap();
            (vms.ask(&vm, 41).await, vm)
        })
    };
    while !guest.was_asked("disk=") {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let locks = {
        let plat = host.planes.platform.try_lock().expect("held by the check");
        plat.vm_locks.clone()
    };
    let lock = locks.try_lock(APP).expect("held by the check");
    let (_, vm) = asks.await.unwrap();
    assert!(!vms.is_same(&vm).await);
    assert!(!lock.waited_for(), "the check queues for the VM's lock");
    let wanted = tokio::time::timeout(Duration::from_millis(20), sleeps.wanted());
    assert!(wanted.await.is_err(), "the sleep was called off");
}

#[tokio::test(start_paused = true)]
async fn a_platform_that_is_held_is_waited_for_a_while() {
    let host = Host::new();
    let vms = vms_of(&host);
    let _held = host.planes.platform.lock().await;
    assert!(vms.running().await.is_none());
    assert_eq!(vms.vm(APP).await.err(), Some(NotNow::Changes));
}

/// Cut off on purpose it can't answer, which is no silence.
#[tokio::test]
async fn a_vm_whose_tap_is_down_isnt_asked() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &[]).await;
    let vms = vms_of(&host);
    // Stands in for a device of the kernel's, whose directory it is looked for in.
    let tap = host.dir.path().join("tap");
    std::fs::create_dir(&tap).unwrap();
    let flags = |f: &str| std::fs::write(tap.join("flags"), f).unwrap();
    flags("0x1003\n");
    let store = host.plat().await.store.clone();
    let mut slot = store.get_vm_allocation(APP).unwrap().unwrap();
    slot.tap_device = format!("../../..{}", tap.display());
    store.save_vm_allocation(&slot).unwrap();
    let vm = vms.vm(APP).await.expect("its TAP is up");
    assert_eq!(vms.is_unchanged(&vm).await, Some(true));
    flags("0x1002\n");
    let unchanged = vms.is_unchanged(&vm).await;
    assert_eq!(unchanged, Some(false), "a silence from before counts");
    let o = check(&vms, APP, &Before::default()).await;
    assert_eq!(o.verdict, Verdict::CantTell(Why::Changes));
    assert!(!guest.was_asked("disk="));
}

/// The row of `shop`'s mailboxes, which are `starting`.
async fn mailboxes(host: &Host) -> MailboxPlane {
    let store = host.plat().await.store.clone();
    let mut shop = crate::vm_test_host::project("shop");
    shop.tenant_id = Some("t1".into());
    store.create_project(&shop).unwrap();
    store.approve_mail("shop", "", 1).unwrap();
    let share = u64::from(MAIL_VM_SHARE_MIB);
    match store.enable_mailboxes("shop", "t1", share, 1).unwrap() {
        PlaneEnable::Enabled(plane) => store.record_mail_vm(&plane).unwrap().plane,
        _ => panic!("not enabled"),
    }
}

#[tokio::test]
async fn a_mail_vm_at_its_steps_after_a_restore_isnt_asked() {
    let host = Host::new();
    let id = "shop.mail";
    let plane = mailboxes(&host).await;
    let _fc = host.run_vm(id).await;
    let _guest = host.guest(id, &[]).await;
    let (store, steps) = {
        let plat = host.plat().await;
        (plat.store.clone(), plat.mail_steps.clone())
    };
    store.step_mailbox_plane(&plane, PlaneStep::On).unwrap();
    let vms = vms_of(&host);
    let vm = vms.vm(id).await.expect("at rest");
    let at_steps = steps.hold("shop");
    assert_eq!(vms.vm(id).await.err(), Some(NotNow::Changes));
    assert!(!vms.is_same(&vm).await, "a silence from before counts");
    drop(at_steps);
    assert!(vms.is_same(&vm).await);
}

/// Which VM it is that can't be asked is told: its disk is copied without.
#[tokio::test]
async fn a_vm_without_an_address_is_told_from_none() {
    let host = Host::new();
    let vms = vms_of(&host);
    assert_eq!(vms.vm(APP).await.err(), Some(NotNow::Changes));
    assert_eq!(vms.current(APP).await, None);
    let _fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let n = host.plat().await.vm_incarnations.current(APP);
    assert_eq!(vms.current(APP).await, n);
    host.unallocate(APP).await;
    assert_eq!(vms.vm(APP).await.err(), n.map(NotNow::CutOff));
    // In somebody's hands it is the same one still, and gone it is none.
    let lock = lock_vm(&host.planes.platform, APP, READ_WAIT).await;
    assert_eq!(vms.current(APP).await, n);
    drop(lock);
    host.plat().await.vms.remove(APP);
    assert_eq!(vms.current(APP).await, None);
}

#[tokio::test]
async fn a_mail_vm_is_asked_only_while_its_mailboxes_are_on() {
    let host = Host::new();
    let id = "shop.mail";
    let store = host.plat().await.store.clone();
    let _guest = host.guest(id, &[]).await;
    assert_eq!(address(&store, id), None, "no mailboxes");
    let plane = mailboxes(&host).await;
    assert_eq!(address(&store, id), None, "starting");
    store.step_mailbox_plane(&plane, PlaneStep::On).unwrap();
    assert!(address(&store, id).is_some());
    store.revoke_mail("shop", "", 2).unwrap();
    assert_eq!(address(&store, id), None, "revoked");
}

/// What the kernel says of a process that has no disk: seen, but with nothing to judge by.
#[tokio::test]
async fn signals_come_from_the_vms_process_alone() {
    let host = Host::new();
    let mut fc = host.run_vm(APP).await;
    let _guest = host.guest(APP, &[]).await;
    let vms = vms_of(&host);
    let vm = vms.vm(APP).await.unwrap();
    let s = vms.signals(&vm).await.expect("it lives");
    assert!(s.firecracker_answers && !s.waits_for_disk);
    assert_eq!((s.device, s.cpu), (None, None));
    vm.fc.kill();
    assert!(fc.killed());
    assert_eq!(vms.signals(&vm).await, None);
}

/// Without the kernel's count of the waiting there is no CPU signal, and so no hang.
#[test]
fn cpu_time_is_what_it_had_and_what_it_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let is = |name, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    is(
        "cpu.stat",
        "usage_usec 1476093\nuser_usec 900000\nsystem_usec 576093\n",
    );
    assert_eq!(cpu(dir.path()), None);
    is(
        "cpu.pressure",
        "some avg10=7.35 avg60=3.30 avg300=1.32 total=27865\n\
         full avg10=0.00 avg60=0.00 avg300=0.00 total=10068\n",
    );
    let (used, waited) = (1_476_093, 27_865);
    assert_eq!(cpu(dir.path()), Some(CpuTime { used, waited }));
    is("cpu.stat", "");
    assert_eq!(cpu(dir.path()), None);
}

#[tokio::test]
async fn a_firecracker_that_doesnt_answer_is_seen() {
    let host = Host::new();
    let _fc = host.run_vm(APP).await;
    let guest = host.guest(APP, &["GET / "]).await;
    let vms = vms_of(&host);
    let vm = vms.vm(APP).await.unwrap();
    assert!(!vms.signals(&vm).await.unwrap().firecracker_answers);
    guest.let_go();
}

#[test]
fn numbers_are_random() {
    let host = Host::new();
    let vms = vms_of(&host);
    let mut numbers: Vec<_> = (0..100).map(|_| vms.number().unwrap()).collect();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(numbers.len(), 100);
    // Not a counter's.
    assert!(numbers.iter().any(|n| *n > u64::MAX / 4));
}
