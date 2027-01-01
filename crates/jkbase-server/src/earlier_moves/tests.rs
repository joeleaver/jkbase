//! Moves on a host whose Firecracker is a script, which starts only with the switch on.

use super::*;
use crate::hibernate::hibernate_if_free;
use crate::vm_test_host::{Host, until};
use jkbase_control::api::EarlierVmsOnHost;

const SYNC: &str = "/_jkbase/sync";

fn mover(h: &Host) -> Mover {
    Mover {
        planes: h.planes.clone(),
        activity: Default::default(),
        held: Arc::new(|_| false),
        one: Arc::default(),
    }
}

/// What a launch in a jail looks for, and can't run.
fn jailer(h: &Host) -> std::path::PathBuf {
    h.dir.path().join("jailer-v1.15.1-x86_64")
}

/// A running VM of the earlier kind whose time is over, with the switch off. Its flush waits.
async fn earlier(h: &Host, id: &str) -> Arc<crate::vm_test_host::Guest> {
    let (guest, _) = h.sleeping(id, &[SYNC]).await;
    h.wake(id).await.unwrap();
    std::fs::write(jailer(h), "").unwrap();
    let mut plat = h.plat().await;
    plat.sleeps.earlier_in_test = Some(true);
    plat.earlier_launch = false;
    guest
}

fn refusal(done: Result<(), NotMoved>) -> String {
    match done {
        Err(NotMoved::Refused(why)) => why,
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn a_move_flushes_stops_and_starts() {
    for (id, asked) in [("moves-end", false), ("moves-asked.db", true)] {
        let h = Host::new();
        let guest = earlier(&h, id).await;
        let m = mover(&h);
        m.activity.write().await.insert(id.into(), Instant::now());
        let moving = tokio::spawn({
            let m = m.clone();
            async move {
                match asked {
                    true => m.move_now(id).await.map_err(|e| format!("{e:?}")),
                    false => m.move_all().await,
                }
            }
        });
        until("the flush", async || guest.was_asked(SYNC)).await;
        h.plat().await.earlier_launch = true;
        guest.let_go();
        moving.await.unwrap().unwrap();
        h.assert_up(id).await;
        assert_eq!(h.starts(), 2, "{id}");
        assert!(!h.has_snapshot(id).await, "{id}");
        assert!(m.activity.read().await.get(id).is_none(), "{id}");
    }
}

/// With the switch off nothing can start here: the first stays down, and the second is let be.
#[tokio::test]
async fn after_one_that_does_not_start_the_others_wait() {
    let h = Host::new();
    for id in ["moves-down-a", "moves-down-b"] {
        h.plat().await.sleeps.earlier_in_test = Some(false);
        earlier(&h, id).await.let_go();
    }
    let m = mover(&h);
    let mut seen = Seen::default();
    m.look(&mut seen).await;
    assert!(seen.rest_until.is_some() && seen.told.is_some());
    assert!(h.state("moves-down-a").await != Some(VmLifecycle::Running));
    assert_eq!(h.state("moves-down-b").await, Some(VmLifecycle::Running));
    m.look(&mut seen).await;
    assert_eq!(h.state("moves-down-b").await, Some(VmLifecycle::Running));
}

/// Each time the VM runs on, unasked.
#[tokio::test]
async fn what_may_not_move_is_refused_untouched() {
    let id = "moves-not";
    let h = Host::new();
    let guest = earlier(&h, id).await;
    let m = mover(&h);
    let now = timestamp();
    let refused = async |what: &str| {
        let why = refusal(m.move_now(id).await);
        assert!(why.contains(what), "{why}");
        m.move_all().await.unwrap();
    };
    h.plat().await.earlier_launch = true;
    refused("--earlier-launch").await;
    h.plat().await.earlier_launch = false;
    h.plat().await.earlier_since = Some(now);
    refused("first hour").await;
    h.plat().await.earlier_since = None;
    refused("can't be read").await;
    h.plat().await.earlier_since = Some(0);
    let store = h.plat().await.store.clone();
    store.set_earlier_deferral(id, now + 600, now).unwrap();
    refused("deferred").await;
    let listed = m.list().await.unwrap();
    assert_eq!((listed.vms.len(), listed.deferrals.len()), (1, 1));
    assert!(listed.vms[0].let_be.is_some() && !listed.vms[0].busy);
    assert!(store.clear_earlier_deferral(id).unwrap());
    let deploying = h.plat().await.deploying.begin(id);
    refused("deployed").await;
    drop(deploying);
    h.plat().await.closing = true;
    refused("stopping").await;
    h.plat().await.closing = false;
    std::fs::remove_file(jailer(&h)).unwrap();
    refused("can't start the next one").await;
    std::fs::write(jailer(&h), "").unwrap();
    h.plat().await.sleeps.earlier_in_test = Some(false);
    refused("earlier release").await;
    assert!(refusal(m.move_now("moves-none").await).contains("no such VM"));
    // Its end isn't here, so only the operator may.
    let mut plat = h.plat().await;
    plat.sleeps.earlier_in_test = Some(true);
    plat.earlier_since = Some(now - policy::FIRST_QUIET);
    assert!(may_replace(&plat, id, By::Operator).is_ok());
    assert!(may_replace(&plat, id, By::End).is_err());
    drop(plat);
    assert!(!guest.was_asked(SYNC));
    assert_eq!(h.starts(), 1);
}

/// The operator was told that it is let be, so it is, though it was on its way out.
#[tokio::test]
async fn a_deferral_during_the_last_flush_counts() {
    for (id, idle) in [("moves-idle-put-off", true), ("moves-put-off", false)] {
        let h = Host::new();
        let guest = earlier(&h, id).await;
        let (m, p) = (mover(&h), h.planes.clone());
        let stopping = tokio::spawn(async move {
            if idle {
                let why = Why::Idle { held: &|_| false };
                let (platform, routing) = (&p.platform, &p.routing);
                hibernate_if_free(id, platform, routing, &p.shipper, why).await;
            } else {
                refusal(m.replace(id, By::End).await);
            }
        });
        until("the flush", async || guest.was_asked(SYNC)).await;
        let (store, now) = (h.plat().await.store.clone(), timestamp());
        store.set_earlier_deferral(id, now + 600, now).unwrap();
        guest.let_go();
        stopping.await.unwrap();
        h.assert_up(id).await;
        assert_eq!(h.starts(), 1, "{id}");
    }
}

/// Restored once after the end: it has its hour, whatever the server does meanwhile, and the term goes
/// with the VM.
#[tokio::test]
async fn a_late_restore_has_a_term_in_the_store() {
    let id = "moves-late";
    let h = Host::new();
    let _guest = earlier(&h, id).await;
    restored(&*h.plat().await, id);
    let m = mover(&h);
    m.look(&mut Seen::default()).await;
    assert_eq!(h.state(id).await, Some(VmLifecycle::Running));
    let plat = h.plat().await;
    let term = plat.store.earlier_vm_term(id).unwrap().unwrap();
    assert!(term > timestamp() + policy::LATE_TERM - 60);
    plat.store.set_earlier_vm_term(id, 1).unwrap();
    assert!(facts(&plat, id).must_move());
    drop(plat);
    h.plat().await.vm_states.remove(id);
    m.look(&mut Seen::default()).await;
    assert_eq!(h.plat().await.store.earlier_vm_term(id).unwrap(), None);
}

#[tokio::test]
async fn a_deferral_that_is_over_goes() {
    let h = Host::new();
    let store = h.plat().await.store.clone();
    let now = timestamp();
    store
        .set_earlier_deferral("vmops-a", now - 10, now - 20)
        .unwrap();
    store
        .set_earlier_deferral("vmops-b", now + 600, now)
        .unwrap();
    end_deferrals(&store, &mut HashSet::new()).unwrap();
    assert_eq!(store.earlier_deferred_projects().unwrap(), ["vmops-b"]);
}
