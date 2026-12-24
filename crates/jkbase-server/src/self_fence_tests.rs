//! The self-fence of a VM that another operation has, and the ticks that finish it.

use super::*;
use crate::vm_test_host::Host;
use jkbase_substrate::{Backend, Caps, Result as LeaseResult};

const A: &str = "vmops-a";
const B: &str = "vmops-b";

/// A lease whose renewals say it is lost while `lost` is set.
struct Flaky {
    inner: Arc<dyn Lease>,
    lost: AtomicBool,
}

impl Backend for Flaky {
    fn backend_name(&self) -> &str {
        "flaky"
    }
    fn caps(&self) -> Caps {
        self.inner.caps()
    }
}

#[async_trait::async_trait]
impl Lease for Flaky {
    async fn acquire(&self, scope: &str, by: &str, ttl: Duration) -> LeaseResult<FenceToken> {
        self.inner.acquire(scope, by, ttl).await
    }
    async fn renew(&self, token: &FenceToken, ttl: Duration) -> LeaseResult<FenceToken> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(SubstrateError::Fenced {
                scope: token.scope.clone(),
            });
        }
        self.inner.renew(token, ttl).await
    }
    async fn release(&self, token: &FenceToken) -> LeaseResult<()> {
        self.inner.release(token).await
    }
    async fn current(&self, scope: &str) -> LeaseResult<Option<FenceToken>> {
        self.inner.current(scope).await
    }
}

async fn fence_of(h: &Host) -> (DiskFence, Arc<Flaky>) {
    let lease = Arc::new(Flaky {
        inner: h.plat().await.lease.clone(),
        lost: AtomicBool::new(true),
    });
    let (platform, routing) = (h.planes.platform.clone(), h.planes.routing.clone());
    let fence = DiskFence::new(platform, routing, lease.clone());
    (fence, lease)
}

/// Fenced and cleaned up: the next request wakes it.
async fn assert_fenced(h: &Host, id: &str) {
    h.free(id).await;
    assert_eq!(h.state(id).await, None);
    assert!(!h.routed(id).await);
    let plat = h.plat().await;
    assert!(!plat.vms.contains_key(id) && !plat.disk_tokens.contains_key(id));
    let lease = plat.lease.acquire(id, "test-host", DISK_LEASE_TTL).await;
    assert!(lease.is_ok(), "the lease is free");
}

/// Killed at once, whoever has it; cleaned up when that one leaves it, though the lease has come back.
#[tokio::test]
async fn a_busy_vm_is_killed_at_once_and_cleaned_up_later() {
    let h = Host::new();
    let mut child = h.run_vm(A).await;
    let held = h.plat().await.vm_locks.try_lock(A);
    let (mut fence, lease) = fence_of(&h).await;
    fence.tick().await;
    assert!(child.killed());
    assert!(h.plat().await.vms.contains_key(A), "the holder's to clean");
    lease.lost.store(false, Ordering::SeqCst);
    fence.tick().await;
    assert!(h.plat().await.disk_tokens.contains_key(A));
    drop(held);
    fence.tick().await;
    assert_fenced(&h, A).await;
}

/// The deploy has taken the VM's handle and waits for its agent: the guest may still write.
#[tokio::test]
async fn a_vm_whose_deploy_waits_for_its_agent_is_killed() {
    let h = Host::new();
    let mut child = h.run_vm(A).await;
    let guest = h.guest(A, &["/_jkbase/sync"]).await;
    let deploy = tokio::spawn(h.deploy(A));
    h.stopping(A).await;
    let (mut fence, _lease) = fence_of(&h).await;
    fence.tick().await;
    assert!(child.killed());
    assert!(!deploy.is_finished());
    guest.let_go();
    assert!(deploy.await.unwrap().is_err());
    h.assert_settled(A).await;
    fence.tick().await;
    assert!(fence.killed.is_empty());
    h.assert_settled(A).await;
}

/// One that won't die doesn't delay the others' fence or renewal.
#[tokio::test]
async fn a_fenced_vm_that_will_not_die_holds_up_no_other() {
    let h = Host::new();
    let stuck = h.run_vm(A).await;
    let mut other = h.run_vm(B).await;
    let (mut fence, _lease) = fence_of(&h).await;
    let tick = tokio::time::timeout(Duration::from_secs(5), fence.tick()).await;
    assert!(tick.is_ok());
    assert!(other.killed());
    // The disk isn't detached under it.
    assert!(h.plat().await.disk_tokens.contains_key(A));
    assert_fenced(&h, B).await;
    drop(stuck);
    assert_fenced(&h, A).await;
}

/// A wake at work is killed no VM and cleaned up nothing under.
#[tokio::test]
async fn a_waking_vm_is_not_cleaned_up_under_its_wake() {
    let h = Host::new();
    let _child = h.run_vm(A).await;
    h.plat()
        .await
        .vm_states
        .insert(A.into(), VmLifecycle::Waking);
    let (mut fence, _lease) = fence_of(&h).await;
    fence.tick().await;
    let plat = h.plat().await;
    assert_eq!(plat.vm_states.get(A), Some(&VmLifecycle::Waking));
    assert!(plat.disk_tokens.contains_key(A));
}
