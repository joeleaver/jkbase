//! [`handle_deploy`]'s refusals against the inbound mail rules it commits: up to the commit point
//! nothing moves them, and a commit that fails is itself a refusal (the old VM and rules stand).

use super::*;
use crate::log_shipper::LogShipper;
use crate::platform::PlatformState;
use crate::vm_ops::deploy_locked;
use crate::vm_test_host::Host;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::Store;
use std::sync::Arc;
use tokio::sync::Mutex;

const RULE: &str = r#"{"inbound":{"route":"/in","recipients":["support"]}}"#;

/// A platform over a fresh `data_dir` whose project `p1` has committed `support` and whose
/// `live` is a new tree (still carrying `support` until a test changes it).
fn setup(dir: &std::path::Path) -> (Arc<Mutex<PlatformState>>, std::path::PathBuf) {
    let live = dir.join("hosting/p1/live");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join("_mail.json"), RULE).unwrap();
    crate::mail_inbound_host::commit_inbound_rules(dir, "p1").unwrap();
    let store = Store::open(&dir.join("db.redb")).unwrap();
    let plat = Arc::new(Mutex::new(PlatformState::for_test(dir, store)));
    (plat, live)
}

/// Run a deploy that must be refused, and check the refusal came BEFORE the commit point: a
/// handle committed and then a refusal would have the control plane record the new version as
/// served while it puts `live` back on the old one.
async fn deploy(dir: &std::path::Path, plat: Arc<Mutex<PlatformState>>) -> anyhow::Error {
    let logs = dir.join("logs");
    let shipper = LogShipper::new(LogStore::new(logs.clone()), logs.join(".cursors.json"));
    let (commit, mut committed) = jkbase_control::api::DeployCommit::channel();
    let vm = plat.lock().await.vm_locks.try_lock("p1").unwrap();
    let planes = Planes {
        platform: plat,
        routing: Default::default(),
        domains: Default::default(),
        shipper,
    };
    let e = deploy_locked(&vm, &planes, &dir.join("hosting/p1/live"), None, commit)
        .await
        .expect_err("refused before teardown");
    assert!(
        committed.try_recv().is_err(),
        "committed before a refusal ({e:#}): `commit.commit()` must follow the last refusal"
    );
    e
}

/// A deploy is marked as such from before it touches a VM, and no longer once it ends, even when it
/// is dropped midway.
#[tokio::test]
async fn a_deploy_is_marked_until_it_ends() {
    let h = Host::new();
    let id = "vmops-a";
    // The deploy waits for its old VM, which won't die.
    let _child = h.run_vm(id).await;
    let live = h.live(id);
    std::fs::create_dir_all(&live).unwrap();
    let (vm, deploying) = {
        let plat = h.plat().await;
        (plat.vm_locks.try_lock(id).unwrap(), plat.deploying.clone())
    };
    {
        let commit = jkbase_control::api::DeployCommit::unobserved();
        let running = deploy_locked(&vm, &h.planes, &live, None, commit);
        tokio::pin!(running);
        tokio::select! {
            ended = &mut running => panic!("not waiting: {ended:?}"),
            () = h.stopping(id) => {}
        }
        assert!(deploying.contains(id));
        assert!(!deploying.contains("vmops-b"));
    }
    assert!(!deploying.contains(id));
}

fn accepts(dir: &std::path::Path, who: &str) -> bool {
    crate::mail_inbound_host::read_committed_inbound(dir, "p1").is_some_and(|c| c.accepts(who))
}

/// Review (PR #173): the copy must sit past the LAST refusal, or a refused deploy's rules answer
/// RCPT under the old code and delivery drops what they accepted. A tier flip refuses at the
/// handler's own re-check; the committed rules must not have moved.
#[tokio::test]
async fn a_refused_deploy_leaves_the_committed_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (plat, live) = setup(dir.path());
    std::fs::write(
        live.join("_mail.json"),
        r#"{"inbound":{"route":"/in","recipients":["sales"]}}"#,
    )
    .unwrap();
    std::fs::write(live.join("_database.json"), r#"{"engine":"rhypedb"}"#).unwrap();
    plat.lock()
        .await
        .store
        .set_deployed_tier("p1", "dedicated")
        .unwrap();
    let e = deploy(dir.path(), plat).await;
    assert!(
        e.downcast_ref::<jkbase_control::api::DeployRefused>()
            .is_some(),
        "{e:#}"
    );
    assert!(accepts(dir.path(), "support") && !accepts(dir.path(), "sales"));
}

/// Review (PR #173): a failed copy only logged, and the deploy went on to boot the new code
/// under the old rules (and the old signing-secret decision). It refuses before teardown now:
/// typed so the control plane restores `live`, and the stale-snapshot clear (the first teardown
/// step) never ran.
#[tokio::test]
async fn a_failed_rules_commit_refuses_before_teardown() {
    let dir = tempfile::tempdir().unwrap();
    let (plat, live) = setup(dir.path());
    let store = plat.lock().await.store.clone();
    // Unreadable: a directory where the sidecar should be (EISDIR on read).
    std::fs::remove_file(live.join("_mail.json")).unwrap();
    std::fs::create_dir(live.join("_mail.json")).unwrap();
    let snapshot = dir.path().join("snapshots/p1");
    std::fs::create_dir_all(&snapshot).unwrap();
    let e = deploy(dir.path(), plat).await;
    assert!(
        e.downcast_ref::<jkbase_control::api::DeployRefused>()
            .is_some(),
        "{e:#}"
    );
    assert!(snapshot.exists(), "refused before teardown");
    assert!(accepts(dir.path(), "support"), "the previous rules stand");
    let slot = store.get_vm_allocation("p1").unwrap();
    assert!(slot.is_none(), "it took a slot, and doesn't need it");
}

/// The block began after the control plane's check: the VM and rules of the old version stand, and
/// the owner is told why.
#[tokio::test]
async fn a_project_over_its_bandwidth_cap_is_refused_before_teardown() {
    let dir = tempfile::tempdir().unwrap();
    let (plat, live) = setup(dir.path());
    let sales = RULE.replace("support", "sales");
    std::fs::write(live.join("_mail.json"), sales).unwrap();
    let store = plat.lock().await.store.clone();
    let now = jkbase_control::auth::timestamp();
    let mut limits = store.get_quota("p1").unwrap();
    limits.bandwidth_bytes_per_month = 1;
    store.set_quota("p1", &limits).unwrap();
    let hour = now / 3600 * 3600;
    store.add_usage("p1", hour, 0, 2, 0, 0, 60).unwrap();
    assert!(store.update_bandwidth_block("p1", now).unwrap());
    let snapshot = dir.path().join("snapshots/p1");
    std::fs::create_dir_all(&snapshot).unwrap();

    let e = deploy(dir.path(), plat).await;
    let refused = e.downcast_ref::<jkbase_control::api::DeployRefused>();
    let told = store.bandwidth_block("p1", now).unwrap();
    assert_eq!(refused.map(|r| r.0.clone()), told, "{e:#}");
    assert!(snapshot.exists(), "refused before teardown");
    assert!(accepts(dir.path(), "support") && !accepts(dir.path(), "sales"));
}

/// With one slot free a dedicated project, which needs two, is refused before anything moves, and
/// leaves the one to others. It used to fail past the commit point.
#[tokio::test]
async fn a_deploy_without_a_slot_for_each_vm_is_refused_before_teardown() {
    let dir = tempfile::tempdir().unwrap();
    let (plat, live) = setup(dir.path());
    std::fs::write(live.join("_mail.json"), RULE.replace("support", "sales")).unwrap();
    std::fs::write(live.join("_database.json"), r#"{"tier":"dedicated"}"#).unwrap();
    let store = plat.lock().await.store.clone();
    for n in 0..252 {
        plat.lock().await.allocate_vm(&format!("other{n}")).unwrap();
    }
    let snapshot = dir.path().join("snapshots/p1");
    std::fs::create_dir_all(&snapshot).unwrap();

    let e = deploy(dir.path(), plat.clone()).await;
    let full = e.downcast_ref::<jkbase_control::api::HostFull>();
    assert!(full.is_some_and(|f| f.0.contains("try again")), "{e:#}");
    assert!(snapshot.exists(), "refused before teardown");
    assert!(accepts(dir.path(), "support") && !accepts(dir.path(), "sales"));
    for id in ["p1", "p1.db"] {
        assert!(store.get_vm_allocation(id).unwrap().is_none(), "{id}");
    }
    assert!(plat.lock().await.allocate_vm("last").is_ok());
}
