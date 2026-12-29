use super::body::ObjectBody;
use super::error::{ObjectError, Result};
use super::tier_types::{ObjectChange, OpenOptions};
use super::types::ObjectMeta;
use crate::index::{Index, Retired, SegRef};
use crate::segments::{FileIdent, SegmentStore, file_ident};
use jkbase_pace::priority::{self, DropAtNormal, Normal};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};
use tokio::runtime::Handle;

/// In-process read pins: segment id → number of live [`ObjectBody`]s reading it. Reclaim
/// skips a pinned segment (it stays garbage; the next sweep retries). The pin is taken
/// and then re-validated against the index (see [`Shared::object`]), so a
/// segment is either pinned before it can be retired, or the reader sees the newer
/// manifest instead.
#[derive(Default)]
pub(super) struct Pins(Mutex<HashMap<String, usize>>);

impl Pins {
    pub(super) fn is_pinned(&self, id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id)
    }
}

/// Held only for its `Drop`, which releases the pins.
pub(super) struct PinGuard(#[allow(dead_code)] Arc<PinSet>);

struct PinSet {
    /// There until dropped.
    shared: Option<Arc<Shared>>,
    ids: Vec<String>,
}

impl PinGuard {
    pub(super) fn new(shared: &Arc<Shared>, segments: &[SegRef]) -> Self {
        let ids: Vec<String> = segments.iter().map(|s| s.id.clone()).collect();
        let mut pins = shared.pins.0.lock().unwrap_or_else(|p| p.into_inner());
        for id in &ids {
            *pins.entry(id.clone()).or_default() += 1;
        }
        drop(pins);
        PinGuard(Arc::new(PinSet {
            shared: Some(shared.clone()),
            ids,
        }))
    }
}

impl Drop for PinSet {
    fn drop(&mut self) {
        let Some(shared) = self.shared.take() else {
            return;
        };
        let mut pins = shared.pins.0.lock().unwrap_or_else(|p| p.into_inner());
        for id in &self.ids {
            if let Some(n) = pins.get_mut(id) {
                *n -= 1;
                if *n == 0 {
                    pins.remove(id);
                }
            }
        }
        drop(pins);
        // A download's end, on a thread that serves others.
        let_go(shared);
    }
}

/// Let go of a store, or of what holds one, on a thread that mustn't wait: if this was the last to
/// hold it, it closes, which writes and syncs, so on a thread of its own.
pub fn let_go<T: Send + Sync + 'static>(of: Arc<T>) {
    if let Some(last) = Arc::into_inner(of) {
        // Can't fail but for want of threads; then it closes here.
        let _ = std::thread::Builder::new().spawn(move || drop(last));
    }
}

/// One open store per root per process: the index file is exclusively locked while open,
/// and two handles on one root would be two views of the truth. Each root has its own
/// slot, so opening (or migrating) one project's store never waits on another's; the
/// map lock is only held to find the slot. Entries are weak, so a store closes once
/// nothing uses it.
pub(super) type Slot = Arc<Mutex<Weak<Shared>>>;
pub(super) static OPEN: LazyLock<Mutex<HashMap<PathBuf, Slot>>> = LazyLock::new(Default::default);

pub(super) struct Shared {
    /// Whoever opens the store next waits for its close.
    pub(super) index: DropAtNormal<Index>,
    pub(super) segments: Arc<dyn SegmentStore>,
    pub(super) pins: Pins,
    pub(super) list_permits: tokio::sync::Semaphore,
    /// This store's turns at copying ([`ObjectStore::copy_turn`](crate::ObjectStore)).
    pub(super) copy_permits: Arc<tokio::sync::Semaphore>,
    /// Index writes queue here, in async land, one at a time per project (redb has a
    /// single writer anyway). Without it a flood of writes would park a blocking-pool
    /// thread each on this project's write lock and starve every other project's work.
    pub(super) write_permit: Arc<tokio::sync::Semaphore>,
    pub(super) index_path: PathBuf,
    /// Identity of the index file this handle opened — see [`ObjectStore::is_current`].
    pub(super) ident: FileIdent,
    /// The server's slow-tier seams, shared by every handle on this root.
    pub(super) tier: RwLock<OpenOptions>,
    /// Segments whose [`local_source`](crate::ObjectStore::local_source) fails.
    #[cfg(feature = "test-support")]
    pub(super) faults: Mutex<HashMap<String, crate::ReadFault>>,
    /// What holds the next [`warm_index`](crate::ObjectStore::warm_index).
    #[cfg(feature = "test-support")]
    pub(super) warm_hold: Mutex<Option<super::warm::WarmHold>>,
}

impl Shared {
    pub(super) fn is_current(&self) -> bool {
        file_ident(&self.index_path).is_ok_and(|id| id == self.ident)
    }

    /// An object as it is now, pinned. Blocking.
    pub(super) fn object(
        self: &Arc<Self>,
        bucket: &str,
        key: &str,
    ) -> Result<(ObjectMeta, ObjectBody)> {
        let _live = Normal::io();
        let mut row = self.index.get_object(bucket, key)?;
        // Pin, then confirm the manifest is still current: if it changed in between, the
        // pinned segments may already be retired (and deleted), so pin the new one. Each
        // retry means the object was rewritten meanwhile; a bound keeps a hot key from
        // spinning a reader forever.
        for _ in 0..16 {
            let pin = PinGuard::new(self, &row.segments);
            let now = self.index.get_object(bucket, key)?;
            if now.segments == row.segments {
                // Refused before a status line is sent: a body that fails on its first
                // remote segment would already have promised the client a 200.
                let remote = self.tier().remote_reader;
                if remote.is_none() && now.segments.iter().any(|s| s.remote.is_some()) {
                    return Err(ObjectError::SlowTierUnavailable);
                }
                let body = ObjectBody {
                    segments: now.segments,
                    store: self.segments.clone(),
                    remote,
                    pin,
                };
                return Ok((now.meta, body));
            }
            row = now;
        }
        Err(ObjectError::Io(std::io::Error::other(
            "object is being rewritten too fast to read",
        )))
    }

    /// Run `f` against the index on the blocking pool. In the normal I/O class, whoever calls: a
    /// commit that writes a page waits for whoever is reading it.
    pub(super) async fn ix<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Index) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let inner = self.clone();
        tokio::task::spawn_blocking(move || {
            let _live = Normal::io();
            f(&inner.index)
        })
        .await
        .map_err(|e| ObjectError::Io(std::io::Error::other(e)))?
    }

    /// [`ix`](Self::ix) for a write transaction: queued behind this project's
    /// `write_permit`.
    ///
    /// A caller on a lowered thread ([`jkbase_pace::priority`]) queues on its blocking thread, at
    /// normal priority: the permit is handed to whoever is next in the queue, and this project's
    /// own writes would wait until that one's runtime, at the lowest, got to poll it. Its pool is
    /// its own, so the wait takes no thread from tenants.
    pub(super) async fn ixw<T: Send + 'static>(
        self: &Arc<Self>,
        f: impl FnOnce(&Index) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if priority::is_lowered() {
            let wanted = Arc::new(());
            let caller = Arc::downgrade(&wanted);
            let inner = self.clone();
            let write = tokio::task::spawn_blocking(move || {
                let _normal = Normal::enter();
                let _permit = Handle::current().block_on(inner.write_permit.acquire());
                // As a caller that goes away while it queues below: nothing is written.
                if caller.strong_count() == 0 {
                    return Err(std::io::Error::other("given up while queued").into());
                }
                f(&inner.index)
            });
            let done = write.await;
            drop(wanted);
            return done.map_err(|e| ObjectError::Io(std::io::Error::other(e)))?;
        }
        // Never closed, so this only ever waits.
        let permit = self.write_permit.clone().acquire_owned().await;
        // Held by the write, not by whoever waits for it: a client that leaves drops the wait, and
        // the next write would park a thread behind this one, as many as it cares to leave.
        self.ix(move |ix| {
            let _permit = permit;
            f(ix)
        })
        .await
    }

    pub(super) fn tier(&self) -> OpenOptions {
        self.tier.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Install the options an open was given; `None` keeps what is installed.
    pub(super) fn set_tier(&self, opts: OpenOptions) {
        let mut t = self.tier.write().unwrap_or_else(|p| p.into_inner());
        if opts.remote_reader.is_some() {
            t.remote_reader = opts.remote_reader;
        }
        if opts.on_remote_retired.is_some() {
            t.on_remote_retired = opts.on_remote_retired;
        }
        if opts.on_object_changed.is_some() {
            t.on_object_changed = opts.on_object_changed;
        }
    }

    /// Make a change to `bucket/key`, and tell the server before and after. In the closure that
    /// commits it: that runs to its end even if the client leaves.
    pub(super) fn changing<T>(
        &self,
        bucket: &str,
        key: &str,
        commit: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.tell(ObjectChange::Coming, bucket, key)?;
        let done = commit()?;
        self.tell(ObjectChange::Made, bucket, key)?;
        Ok(done)
    }

    pub(super) fn tell(&self, change: ObjectChange, bucket: &str, key: &str) -> Result<()> {
        match self.tier().on_object_changed {
            Some(hook) => Ok(hook(change, bucket, key)?),
            None => Ok(()),
        }
    }

    /// Hand remote segments a commit retired to the server's hook, then delete the bytes
    /// of retired local segments no reader holds and forget them. Best effort: what
    /// fails or is pinned stays garbage for the sweeper (remote garbage stays in the index
    /// whether or not a hook is installed).
    pub(super) async fn reclaim(self: &Arc<Self>, retired: Retired) -> Result<usize> {
        if !retired.remote.is_empty()
            && let Some(hook) = self.tier().on_remote_retired
        {
            hook(&retired.remote);
        }
        let ids = retired.local;
        let mut n = 0;
        // Forgotten in chunks, so a big reclaim (an aborted 10 000-part upload) commits as
        // it goes rather than in one transaction at the end.
        for chunk in ids.chunks(1_000) {
            let mut gone = Vec::with_capacity(chunk.len());
            for id in chunk {
                if !self.pins.is_pinned(id) && self.segments.delete(id).await.is_ok() {
                    gone.push(id.clone());
                }
            }
            n += gone.len();
            if !gone.is_empty() {
                self.ixw(move |ix| ix.forget_segments(&gone)).await?;
            }
        }
        Ok(n)
    }
}
