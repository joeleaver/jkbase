//! The tenant-facing S3 object-store HTTP service (host `storage.{domain}`).
//!
//! This is the multi-tenant front for the `jkbase-objectstore` engine. The engine
//! is a single-store library; here we add what makes it a platform product:
//!
//! - **SigV4 → project**: every request is authenticated with the control plane's
//!   access-key store. The key resolves to exactly one project, and the request is
//!   served from THAT project's object-store root (`{data_dir}/objectstore/{id}`) —
//!   filesystem-level tenant isolation, not a shared namespace + ACL.
//! - **Host binding**: SigV4 signs the `Host` header, but the edge proxy rewrites
//!   Host to the local backend address when forwarding. We therefore verify against
//!   a CONFIGURED public host (`storage.{domain}`), never the received one.
//! - **Delete safety (P0-DEL-1)**: every request that resolves a project holds that project's
//!   write gate ([`jkbase_control::project_gate`]) from its owner check to its last write, and
//!   aborts when a delete starts draining it. Delete drains the gate, evicts the cached entry
//!   and only then removes the root, so a request authenticated before the delete can't write
//!   (or lazily recreate the root) after it — into what is, once the slug is re-registered,
//!   another tenant's store.
//! - **Quota**: object writes are gated against the project's storage cap with an
//!   authoritative base (re-walked on a TTL) plus an in-flight reservation that
//!   fails CLOSED — it over-counts rather than under, so the cap can't be raced.
//! - **Slow tier** ([`slow`]): the write's class, the owner's slow budget, the slow-read cap,
//!   the early-delete ledger and the delete handover of remote segments.
//!
//! Strangers' reads of public files don't come this way: [`public_files`].
//!
//! Per the no-S3-for-control-plane rule this never touches the control app's state;
//! it runs as its own local listener that the proxy forwards `storage.{domain}` to.

use axum::{
    Router,
    extract::{Request, State},
    response::Response,
    routing::{delete, get},
};
use jkbase_control::api::LayerCaches;
use jkbase_control::project_gate::{ProjectWriteGates, ProjectWriteGuard};
use jkbase_control::store::Store;
use jkbase_objectstore::{ObjectError, ObjectStore, OpenOptions, let_go};
use jkbase_pace::priority::Normal;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OwnedMutexGuard;
use tracing::warn;

mod backup_state;
mod bucket_cors;
mod console;
mod copy;
mod download_owner;
pub mod host_upload;
mod opener;
mod public_files;
mod quota;
mod request;
mod s3;
pub mod slow;

pub use slow::handover::reap_orphan_roots;

use console::{
    console_create_bucket, console_delete_bucket, console_delete_object, console_get_object,
    console_list_buckets, console_list_objects, console_put_object,
};
pub use request::is_valid_project_id;

/// How often a project's authoritative on-disk footprint is re-walked. Between
/// refreshes, write reservations accumulate so the cap holds within the window;
/// short enough that deleted space frees quickly AND that the documented soft-cap
/// overshoot window (a tenant's own concurrent writes racing a re-walk) stays small,
/// long enough to keep the dir-walk off the per-request hot path (and out of reach
/// as an O(n²) amplifier). Lowered 10s→3s to tighten the overshoot window ~3×
/// (residual #1) — the full hard cap would need per-mutation ledger reconciliation.
const QUOTA_TTL: Duration = Duration::from_secs(3);

/// Bound the per-project entry cache so a churn of distinct project ids can't grow
/// it without limit. Entries are cheap to reopen (a stateless `ObjectStore` + fresh
/// usage counters) and the per-request owner re-check makes a stale one safe, so
/// arbitrary eviction when over the cap is fine.
const PROJECT_CACHE_CAP: usize = 4096;

/// Cap on concurrent in-flight (un-completed) multipart uploads per project — a
/// floor against `.uploads/{id}` staging-dir / inode amplification (staging already
/// counts toward the tenant's own byte quota, so this is defense-in-depth).
const MAX_INFLIGHT_UPLOADS: u64 = 1000;

/// Mutable per-project usage accounting, guarded by its OWN lock so one project's
/// (potentially large) dir-walk never blocks another project's requests. Both bytes
/// AND object count are gated; each carries an in-flight reservation that fails
/// CLOSED (over-counts) until the next authoritative TTL re-walk reconciles it.
struct Usage {
    base_bytes: u64,
    base_objects: u64,
    base_buckets: u64,
    sampled_at: Instant,
    reserved_bytes: u64,
    reserved_objects: u64,
    reserved_buckets: u64,
    /// Bumped by every forced re-walk ([`ObjectStoreService::invalidate_usage_sample`]): a walk
    /// that one overtook is adopted but left stale ([`Usage::adopt_walk`]), so its pre-free base
    /// is never taken as fresh, yet the sample never falls further behind than one walk.
    epoch: u64,
}

struct ProjectEntry {
    store: Arc<ObjectStore>,
    usage: Mutex<Usage>,
}

pub struct ObjectStoreService {
    data_dir: PathBuf,
    control: Store,
    /// Shared with the control plane's delete (the SAME instance), see the module docs.
    gates: Arc<ProjectWriteGates>,
    public_host: String,
    projects: Mutex<HashMap<String, Arc<ProjectEntry>>>,
    /// One opener per project at a time. Requests for a project whose store is still
    /// opening (a layout-1 migration can take seconds) wait here, in async land, instead
    /// of each parking a blocking-pool thread on the store's open slot. One small entry
    /// per project ever opened (bounded by the registered projects).
    opening: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The projects' per-target build caches, shed when a write is refused for the storage
    /// quota (they're rebuildable, so they never cost a tenant a write). `None` ⇒ no builds.
    layer_caches: Option<Arc<dyn LayerCaches>>,
    /// In-flight slow-tier reservations, per owner (see `slow::budget`).
    slow_budgets: slow::SlowBudgets,
    /// Each project's slow reads this month (see `slow::read_meter`).
    slow_months: Arc<slow::read_meter::SlowReadMonths>,
    /// The remote side, when configured (see `slow::tier`).
    slow_tier: Option<slow::tier::SlowTier>,
    /// One remote reader per project (see `slow::tier`).
    readers: Mutex<HashMap<String, Arc<crate::slow_remote::reader::RemoteSegments>>>,
    /// Opens stores for the public files address.
    opener: opener::Opener,
    /// Why files wait to go off-host.
    backup_state: backup_state::BackupState,
}

impl ObjectStoreService {
    pub fn new(
        data_dir: PathBuf,
        control: Store,
        public_host: String,
        gates: Arc<ProjectWriteGates>,
    ) -> Self {
        Self {
            data_dir,
            gates,
            public_host,
            projects: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
            layer_caches: None,
            slow_budgets: Default::default(),
            slow_months: Arc::new(slow::read_meter::SlowReadMonths::new(control.clone())),
            slow_tier: None,
            readers: Mutex::new(HashMap::new()),
            opener: Default::default(),
            backup_state: Default::default(),
            control,
        }
    }

    /// What every open of `project_id`'s store installs: the project's remote reader (when the
    /// slow tier is on) and the early-delete notice. Every open in this service passes both, so
    /// no handle drops the reader or retires a remote segment unannounced.
    fn open_options(&self, project_id: &str) -> OpenOptions {
        OpenOptions {
            remote_reader: self.remote_reader(project_id),
            on_remote_retired: Some(slow::ledger::retired_hook(
                self.control.clone(),
                project_id.to_string(),
            )),
            on_object_changed: Some(crate::cdn_purge::changed_hook(
                self.control.clone(),
                project_id.to_string(),
            )),
        }
    }

    /// Shed `caches` (the SAME per-cache locks the builds take) before refusing a write for the
    /// storage quota.
    pub fn with_layer_caches(mut self, caches: Option<Arc<dyn LayerCaches>>) -> Self {
        self.layer_caches = caches;
        self
    }

    /// The axum app: a single fallback that authenticates, resolves the project,
    /// gates writes, and dispatches into the per-project engine router.
    pub fn into_router(self: Arc<Self>) -> Router {
        // The Bearer-authenticated CONSOLE object API (`/_console/*`) lives on this same
        // service — the only component allowed to touch a tenant's store (the control
        // plane must not, per the no-S3-for-control-plane rule). It reuses this service's
        // per-project isolation + quota machinery; auth is the session Bearer token, not
        // SigV4, so no tenant secret ever reaches the browser. CORS is scoped to the
        // console sub-router only — the S3 fallback gets no CORS headers. The `_console`
        // path can't collide with a bucket (underscore is illegal in bucket names).
        let cors = self.console_cors();
        let console = Router::new()
            .route(
                "/_console/projects/{id}/buckets",
                get(console_list_buckets).post(console_create_bucket),
            )
            .route(
                "/_console/projects/{id}/buckets/{bucket}",
                delete(console_delete_bucket),
            )
            .route(
                "/_console/projects/{id}/buckets/{bucket}/objects",
                get(console_list_objects),
            )
            .route(
                "/_console/projects/{id}/buckets/{bucket}/object",
                get(console_get_object)
                    .put(console_put_object)
                    .delete(console_delete_object),
            )
            .layer(cors);
        Router::new()
            .merge(console)
            .fallback(dispatch)
            .layer(axum::middleware::from_fn(download_owner::name_owner))
            .with_state(self)
    }

    /// Get-or-open the per-project entry. Opening creates `{data_dir}/objectstore/{id}`
    /// lazily (mirrors how data disks / content images are made on first use).
    ///
    /// Opening is blocking work (redb open + recovery, and a layout-1 migration on the
    /// first open after the index layout shipped), so it runs on the blocking pool and
    /// never under the `projects` lock: a slow open stalls only that project's requests.
    async fn project_entry(&self, project_id: &str) -> std::io::Result<Arc<ProjectEntry>> {
        // Defense-in-depth: project_id becomes a path component for the store root.
        // The control plane only ever mints keys for validated `[a-z0-9-]` slugs, but
        // refuse to join anything else (esp. empty → the shared `objectstore/` parent)
        // so a malformed id that ever lands in ACCESS_KEYS fails closed here too.
        if !is_valid_project_id(project_id) {
            return Err(std::io::Error::other(format!(
                "invalid project id {project_id:?}"
            )));
        }
        if let Some(entry) = self.opened(project_id) {
            return Ok(entry);
        }
        let opening = self.opening_gate(project_id).lock_owned().await;
        self.open_entry(project_id, opening).await
    }

    /// [`project_entry`](Self::project_entry) for whoever has the project's opening gate.
    async fn open_entry(
        &self,
        project_id: &str,
        opening: OwnedMutexGuard<()>,
    ) -> std::io::Result<Arc<ProjectEntry>> {
        // Whoever held the gate before us may have opened it already.
        if let Some(entry) = self.opened(project_id) {
            return Ok(entry);
        }
        let (store, _opening) = self.open_store_at(project_id, opening).await?;
        let (entry, gone) = self.keep_entry(project_id, store);
        close_off_runtime(gone);
        Ok(entry)
    }

    /// Open the store, uncached. The open goes on if this caller goes away, and keeps the opening
    /// gate (until the store is closed again): the next caller waits in async land, not on another
    /// thread of the pool.
    async fn open_store_at(
        &self,
        project_id: &str,
        opening: OwnedMutexGuard<()>,
    ) -> std::io::Result<(ObjectStore, OwnedMutexGuard<()>)> {
        let root = self.data_dir.join("objectstore").join(project_id);
        let opts = self.open_options(project_id);
        let open = move || (ObjectStore::open_with(&root, opts), opening);
        let (store, opening) = tokio::task::spawn_blocking(open)
            .await
            .map_err(std::io::Error::other)?;
        let store = store.map_err(|e| {
            let kind = match &e {
                ObjectError::Io(e) => e.kind(),
                _ => std::io::ErrorKind::Other,
            };
            std::io::Error::new(kind, format!("open object store: {e}"))
        })?;
        Ok((store, opening))
    }

    /// The cached entry, if it is still good. Never opens a store, and never closes one here: for
    /// threads that must wait for neither. A store is stateful (its index is open), so an entry is
    /// only good while its index is still the one on disk: a project deleted and recreated under
    /// the same id must not keep writing into the old incarnation's unlinked index.
    fn opened(&self, project_id: &str) -> Option<Arc<ProjectEntry>> {
        let entry = self.projects.lock().unwrap().get(project_id).cloned()?;
        // Not under the lock, which every project's requests take: this asks the disk.
        if entry.store.is_current() {
            return Some(entry);
        }
        let_go(entry);
        None
    }

    fn opening_gate(&self, project_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut opening = self.opening.lock().unwrap();
        opening.entry(project_id.to_string()).or_default().clone()
    }

    /// Cache `store`, whose opening gate the caller holds; with it comes the entry that had to go
    /// for it, for the caller to close.
    fn keep_entry(
        &self,
        project_id: &str,
        store: ObjectStore,
    ) -> (Arc<ProjectEntry>, Option<Arc<ProjectEntry>>) {
        let entry = Arc::new(ProjectEntry {
            store: Arc::new(store),
            usage: Mutex::new(Usage {
                base_bytes: 0,
                base_objects: 0,
                base_buckets: 0,
                // Force a fresh walk on the first write (sampled "in the past").
                sampled_at: Instant::now()
                    .checked_sub(QUOTA_TTL)
                    .unwrap_or_else(Instant::now),
                reserved_bytes: 0,
                reserved_objects: 0,
                reserved_buckets: 0,
                epoch: 0,
            }),
        });
        let mut map = self.projects.lock().unwrap();
        // Keep the cache bounded: evict an arbitrary entry once at capacity (cheap to
        // reopen). Never evicts the one we're about to insert.
        let victim = if map.len() >= PROJECT_CACHE_CAP && !map.contains_key(project_id) {
            map.keys().next().cloned()
        } else {
            None
        };
        let evicted = victim.and_then(|v| map.remove(&v));
        // Or the one no longer good that was here.
        let replaced = map.insert(project_id.to_string(), entry.clone());
        (entry, evicted.or(replaced))
    }

    /// `project_id`'s cached store, if one is open and still current. Never opens one.
    fn cached_store(&self, project_id: &str) -> Option<Arc<ObjectStore>> {
        // Every object request takes this lock, on a thread that serves tenants.
        let _normal = Normal::enter();
        self.opened(project_id).map(|e| e.store.clone())
    }

    /// Enter `project_id`'s write gate and confirm, while holding it, that the project still
    /// exists and is `tenant_id`'s. `None` = gone or not theirs. The caller keeps the guard
    /// until its last write (see the module docs).
    async fn enter_owned(&self, project_id: &str, tenant_id: &str) -> Option<ProjectWriteGuard> {
        let gate = self.gates.enter(project_id).await;
        match self.control.get_project(project_id) {
            Ok(Some(p)) if p.tenant_id.as_deref() == Some(tenant_id) => {
                download_owner::note(project_id);
                Some(gate)
            }
            _ => None,
        }
    }

    /// Drop a project's cached entry. Delete calls this (through the control plane's
    /// `ObjectStoreHooks::evict`) while holding the project's drained write gate, before the
    /// root is removed, so nothing can reuse the deleted incarnation's open index.
    pub fn invalidate(&self, project_id: &str) {
        let stale = self.projects.lock().unwrap().remove(project_id);
        self.forget_slow(project_id);
        self.backup_state.forget(project_id);
        close_off_runtime(stale);
    }

    /// A deleted project's reader and read figure go with it: a project recreated under the
    /// same id starts afresh.
    fn forget_slow(&self, project_id: &str) {
        self.readers.lock().unwrap().remove(project_id);
        self.slow_months.forget(project_id);
    }

    /// [`invalidate`](Self::invalidate), returning once the entry's handle is dropped: with no
    /// other holder (the caller holds the drained gate) the index is closed by then, so a root
    /// removed next never receives its last flush.
    pub(crate) async fn evict_now(&self, project_id: &str) {
        let stale = self.projects.lock().unwrap().remove(project_id);
        self.forget_slow(project_id);
        self.backup_state.forget(project_id);
        if let Some(entry) = stale {
            let _ = tokio::task::spawn_blocking(move || drop(entry)).await;
        }
    }

    /// Sweep every registered project's store: abort abandoned multipart uploads, reclaim
    /// unreachable segments, and record its remote garbage in the early-delete ledger (the
    /// durable catch-up behind the engine's notice, `slow::ledger`). Returns the number of
    /// uploads aborted. Driven on boot (which is also when a layout-1 store gets migrated) + on
    /// a timer. It holds each project's write gate for its pass, so a delete's drain waits it
    /// out; the slow-tier passes (`slow_remote::runner`) do the same, which is what lets delete
    /// stop them.
    pub async fn sweep_all_stale_uploads(&self, max_age: Duration) -> usize {
        let projects = match self.control.list_projects() {
            Ok(p) => p,
            Err(_) => return 0,
        };
        let mut total = 0usize;
        for p in projects {
            if !is_valid_project_id(&p.id) {
                continue;
            }
            // Opening can recreate parts of the root: under the write gate, and only while the
            // project still exists (P0-DEL-1) — the listing above may predate a delete.
            let _gate = self.gates.enter(&p.id).await;
            let tenant = match self.control.get_project(&p.id) {
                Ok(Some(now)) => now.tenant_id,
                _ => continue,
            };
            let root = self.data_dir.join("objectstore").join(&p.id);
            if !tokio::fs::try_exists(&root).await.unwrap_or(false) {
                continue;
            }
            // Opening may migrate a layout-1 store (first boot of the index layout). Behind the
            // opening gate, so that who wants the store meanwhile waits for it there.
            let opening = self.opening_gate(&p.id).lock_owned().await;
            let store = match self.open_store_at(&p.id, opening).await {
                Ok((store, _opening)) => store,
                Err(e) => {
                    warn!(project = %p.id, error = %e, "object-store: open failed during sweep");
                    continue;
                }
            };
            match store.sweep_stale_uploads(max_age).await {
                Ok(n) => total += n,
                Err(e) => warn!(project = %p.id, error = %e, "object-store: sweep failed"),
            }
            if let Err(e) =
                slow::ledger::catch_up(&self.control, &store, &p.id, tenant.as_deref()).await
            {
                warn!(project = %p.id, error = %e, "object-store: slow ledger catch-up failed");
            }
            close_off_runtime(Some(store));
        }
        total
    }
}

/// Drop what may be the last handle on a project store on the blocking pool: closing a
/// redb index flushes and fsyncs, which must not run on an async worker.
fn close_off_runtime<T: Send + 'static>(handle: Option<T>) {
    if let Some(h) = handle {
        tokio::task::spawn_blocking(move || drop(h));
    }
}

async fn dispatch(State(svc): State<Arc<ObjectStoreService>>, req: Request) -> Response {
    svc.handle(req).await
}

#[cfg(test)]
mod tests;
