use super::*;
use jkbase_substrate::{Backend, BlockDevice, Caps, FlockLease};
use std::sync::atomic::{AtomicU32, Ordering};

/// A disk whose attach takes a while, counting how many run and the most at once.
#[derive(Default)]
struct SlowDisk {
    running: AtomicU32,
    most: AtomicU32,
    ended: AtomicU32,
}

impl Backend for SlowDisk {
    fn backend_name(&self) -> &str {
        "slow"
    }
    fn caps(&self) -> Caps {
        Caps::NODE_LOCAL_RWO
    }
}

#[async_trait::async_trait]
impl DataDiskProvider for SlowDisk {
    async fn ensure(&self, _: &str, _: u64) -> jkbase_substrate::Result<Ensured> {
        Ok(Ensured::Unchanged)
    }
    async fn exists(&self, _: &str) -> jkbase_substrate::Result<bool> {
        Ok(true)
    }
    async fn attach_rwo(&self, _: &str, _: &FenceToken) -> jkbase_substrate::Result<BlockDevice> {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        self.ended.fetch_add(1, Ordering::SeqCst);
        Ok(BlockDevice {
            path: "/dev/slow".into(),
        })
    }
    async fn detach(&self, _: &str) -> jkbase_substrate::Result<()> {
        Ok(())
    }
    async fn destroy(&self, _: &str) -> jkbase_substrate::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_dropped_boots_attach_ends_before_the_next_begins() {
    let dir = tempfile::tempdir().unwrap();
    let slow = Arc::new(SlowDisk::default());
    let dd: Arc<dyn DataDiskProvider> = slow.clone();
    let ls: Arc<dyn Lease> = Arc::new(FlockLease::open(dir.path(), "h").unwrap());
    let launcher = Launcher::without_server(dir.path());
    for _ in 0..20 {
        let boot = fence_data_disk(&dd, &ls, "h", "p", 1, &launcher);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), boot)
                .await
                .is_err()
        );
    }
    let guard = fence_data_disk(&dd, &ls, "h", "p", 1, &launcher)
        .await
        .unwrap();
    assert_eq!(
        slow.most.load(Ordering::SeqCst),
        1,
        "never two attaches at once"
    );
    // Begun attaches all ran to their end.
    assert_eq!(slow.running.load(Ordering::SeqCst), 0);
    assert!(slow.ended.load(Ordering::SeqCst) >= 2);
    guard.release().await;
}

/// A disk somebody has: attaching waits its 10 s.
#[derive(Default)]
struct BusyDisk {
    asked: AtomicU32,
}

impl Backend for BusyDisk {
    fn backend_name(&self) -> &str {
        "busy"
    }
    fn caps(&self) -> Caps {
        Caps::NODE_LOCAL_RWO
    }
}

#[async_trait::async_trait]
impl DataDiskProvider for BusyDisk {
    async fn ensure(&self, _: &str, _: u64) -> jkbase_substrate::Result<Ensured> {
        Ok(Ensured::Unchanged)
    }
    async fn exists(&self, _: &str) -> jkbase_substrate::Result<bool> {
        Ok(true)
    }
    async fn attach_rwo(&self, id: &str, _: &FenceToken) -> jkbase_substrate::Result<BlockDevice> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(10)).await;
        Err(SubstrateError::DiskInUse {
            scope: id.into(),
            by: "/dev/loop-busy".into(),
            waited: Duration::from_secs(10),
        })
    }
    async fn detach(&self, _: &str) -> jkbase_substrate::Result<()> {
        Ok(())
    }
    async fn destroy(&self, _: &str) -> jkbase_substrate::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_disk_that_stays_in_use_is_an_error_after_one_wait() {
    let began = tokio::time::Instant::now();
    let busy = Arc::new(BusyDisk::default());
    let dd: Arc<dyn DataDiskProvider> = busy.clone();
    let token = FenceToken {
        scope: "p".into(),
        epoch: 1,
        holder: "h".into(),
        source_id: "s".into(),
    };
    assert!(fence_attach(&dd, "p", &token, 1).await.is_err());
    assert_eq!(busy.asked.load(Ordering::SeqCst), 1);
    assert!(began.elapsed() < Duration::from_secs(14));
}

/// A lease on a disk that is slow for `takes`.
struct SlowLease(FlockLease, Duration);

impl Backend for SlowLease {
    fn backend_name(&self) -> &str {
        "slow"
    }
    fn caps(&self) -> Caps {
        self.0.caps()
    }
}

#[async_trait::async_trait]
impl Lease for SlowLease {
    async fn acquire(
        &self,
        scope: &str,
        holder: &str,
        ttl: Duration,
    ) -> jkbase_substrate::Result<FenceToken> {
        self.0.acquire(scope, holder, ttl).await
    }
    async fn renew(
        &self,
        token: &FenceToken,
        ttl: Duration,
    ) -> jkbase_substrate::Result<FenceToken> {
        tokio::time::sleep(self.1).await;
        self.0.renew(token, ttl).await
    }
    async fn release(&self, token: &FenceToken) -> jkbase_substrate::Result<()> {
        self.0.release(token).await
    }
    async fn current(&self, scope: &str) -> jkbase_substrate::Result<Option<FenceToken>> {
        self.0.current(scope).await
    }
}

#[tokio::test]
async fn a_copys_lease_outlives_a_boot_dropped_while_it_renews() {
    let dir = tempfile::tempdir().unwrap();
    let open = || FlockLease::open(dir.path(), "h").unwrap();
    let mut lease = SlowLease(open(), Duration::from_secs(60));
    let held = lease.acquire("p", "h", DISK_LEASE_TTL).await.unwrap();
    let copy = std::cell::RefCell::new(Some(held.clone()));
    let boot = taken_over(&lease, &held, || copy.borrow_mut().take());
    let dropped = tokio::time::timeout(Duration::from_millis(20), boot).await;
    assert!(dropped.is_err());
    assert!(copy.borrow().is_some(), "lost with the boot");
    // The next boot has it from there.
    lease.1 = Duration::ZERO;
    let next = taken_over(&lease, &held, || copy.borrow_mut().take()).await;
    assert!(next.is_some() && copy.borrow().is_none());
    // One that is no longer good is taken from the copy all the same.
    lease.release(&held).await.unwrap();
    *copy.borrow_mut() = Some(held.clone());
    let lost = taken_over(&lease, &held, || copy.borrow_mut().take()).await;
    assert!(lost.is_none() && copy.borrow().is_none());
}

#[tokio::test]
async fn disk_lease_renewal_signals_loss_after_release() {
    // The self-fence trigger (HA P2): while we hold the disk lease, renew succeeds;
    // once it is lost (here: released ≈ superseded by a survivor / expired under a
    // partition), renew fails — that Err is what drives self_fence_project.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let leases = std::env::temp_dir().join(format!("jkbase-diskfence-{nanos}"));
    let l = jkbase_substrate::FlockLease::open(leases.clone(), "host-a").unwrap();
    let t = l.acquire("proj-x", "host-a", DISK_LEASE_TTL).await.unwrap();
    assert!(
        l.renew(&t, DISK_LEASE_TTL).await.is_ok(),
        "held → renew succeeds (no fence)"
    );
    l.release(&t).await.unwrap();
    assert!(
        l.renew(&t, DISK_LEASE_TTL).await.is_err(),
        "lost → renew fails → self-fence fires"
    );
    let _ = std::fs::remove_dir_all(&leases);
}
