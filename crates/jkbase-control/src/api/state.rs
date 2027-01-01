//! Shared handler state: the server-provided callbacks, [`AppState`] and the per-project
//! deploy lock.

use super::*;
use std::sync::atomic::AtomicBool;

/// Boot the project's runtime on the tree just swapped live: called with
/// `(project_id, version, commit)` by deploy, build, rollback and restart. The callback calls
/// [`DeployCommit::commit`] at the deploy's commit point (past its last refusal, as it starts
/// tearing down the old VM), and may return [`DeployRefused`] or
/// [`HostFull`] only before that. See
/// [`DeployCommit`] for what each outcome means.
pub type DeployCallback = Box<
    dyn Fn(String, u64, DeployCommit) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>
        + Send
        + Sync,
>;

/// Server-side refusal checks for a deployment tree that is about to go live: called with
/// `(project_id, deployment_dir)` BEFORE the `live` swap (deploy, build, schema push, rollback),
/// so a refused version never becomes what the next wake/restart/resume boots. Pure policy only
/// (e.g. the [R4] managed-DB tier-flip guard) — it must not touch the running VM. Any `Err` is a
/// refusal ([`DeployRefused`], HTTP 409); the project stays on its previous version.
pub type DeployPrecheckCallback = Box<
    dyn Fn(String, PathBuf) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>>
        + Send
        + Sync,
>;

/// Fully reap a deleted project's runtime resources — stop its VM, free the
/// IP/TAP allocation, and remove its on-disk artifacts. Mirrors `DeployCallback`
/// (control owns no orch dependency); the server binary provides the impl.
pub type TeardownCallback =
    Box<dyn Fn(String) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

/// What to tear down when a managed-DB credential is revoked ([R5]): a single revoked
/// key, or every relay for a deleted/transferred project.
pub enum DbRevokeScope {
    Key(String),
    Project(String),
}

/// Fire-and-forget: force-close LIVE managed-DB reach-plane relays on key revocation or
/// project delete/transfer ([R5]) — blocking new connects isn't enough, the attacker must
/// be out NOW. The server wires this to the relay registry's `cancel_key`/`cancel_project`;
/// control owns no proxy dependency (mirrors `CertRequest`).
pub type DbRevokeCallback = Arc<dyn Fn(DbRevokeScope) + Send + Sync>;

/// Kick off a managed-DB backup for `(project_id, backup_id)`: resolve the running VM, pull
/// the tar from the in-VM DB's `/admin/backup/stream`, stream it into the platform backup
/// store, and flip the catalog row to Complete/Failed. Fire-and-forget (the server impl
/// spawns the executor; the CLI polls the catalog). Control owns no orch/object-store
/// dependency — the server binary provides the impl (mirrors [`DbRevokeCallback`]).
pub type DbBackupCallback = Arc<dyn Fn(String, String) + Send + Sync>;

/// Drive the managed-DB restore just begun for `project_id`: read its backup's tar from the
/// platform store and push it to the agent, which untars it and respawns rhypedb with
/// `RHYPEDB_RESTORE_FROM`. Fire-and-forget: the server impl spawns the executor, which must end
/// the restore on record ([`Store::end_db_restore`]) however it goes.
pub type DbRestoreCallback = Arc<dyn Fn(String, crate::store::DbRestore) + Send + Sync>;

/// Destroy a project's dedicated-tier DB VM (`{id}.db`) and its data disk `{id}.db.img` — the
/// tenant's explicit, irreversible reclaim of a dedicated database (e.g. one stranded when the
/// project left the dedicated tier, which no deploy will ever reap on its own). A co-located DB
/// lives on the app VM's own disk and is never touched. The server binary provides the impl
/// (mirrors [`TeardownCallback`]).
pub type DbDropCallback = Box<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = anyhow::Result<DbDropOutcome>> + Send>>
        + Send
        + Sync,
>;

/// What a [`DbDropCallback`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbDropOutcome {
    /// The DB VM and its disk are gone.
    Dropped,
    /// There was no dedicated DB VM or disk.
    NothingToDrop,
    /// Something else still holds the DB VM — a wake / hibernate / boot still in flight after the
    /// wait, or its disk lease (a fence in progress) — so nothing was touched (retry).
    Busy,
}

/// An op the owner's DB tools forward to the project's managed DB. Each maps to exactly ONE
/// hard-coded rhypedb route — the agent picks the path per variant, so there is no host- or
/// console-controlled path passthrough. Three are on rhypedb's OPEN loopback plane (`/query`,
/// `/schema`, `/status`); [`DbQueryOp::RewriteCovers`] is the single `/admin/*` route reachable
/// here, and the agent authorizes it with the in-guest admin token (never seen by the host or the
/// owner). See `docs/managed-rhypedb-*`.
pub enum DbQueryOp {
    /// `POST /query` — the path query language (filter/traverse/limit/create/update/…).
    Query(String),
    /// `GET /schema` — schema introspection (types, fields, the relationship graph, SDL).
    Schema,
    /// `GET /status` — metering counts (objects/edges/vectors/queries).
    Status,
    /// `POST /admin/rewrite-covers` — bring every stored cover up to the current engine's rules
    /// (repairs an old-engine store whose `/status` reports `cover_peers_sound: false`). Mutating
    /// and long-running but idempotent + interruptible: a rerun redoes only what is still stale.
    /// The server single-flights it per project, holds the DB VM warm, and bounds it with a long
    /// deadline of its own.
    RewriteCovers,
}

/// The verbatim engine result of a [`DbQueryOp`]: rhypedb's own HTTP status + JSON body,
/// passed back to the console UNCHANGED so query/parse/governor errors (400) surface as-is.
pub struct DbQueryResult {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Proxy a console DB read/write to the project's managed DB: wake the VM, reach the agent
/// over its eth0 splice seam (secret-gated), and forward to the in-VM DB's open loopback HTTP
/// plane. Owner-scoped at the router. `Err(String)` is a transport/wake failure; the engine's
/// own errors ride back inside `Ok(DbQueryResult { status: 4xx, .. })`. The server binary
/// provides the impl (control owns no orch dependency; mirrors [`DbBackupCallback`]).
pub type DbQueryCallback = Arc<
    dyn Fn(String, DbQueryOp) -> Pin<Box<dyn Future<Output = Result<DbQueryResult, String>> + Send>>
        + Send
        + Sync,
>;

/// An app password to be made, once whoever asks was found to be allowed it.
pub struct PasswordRequest {
    pub project_id: String,
    pub tenant_id: String,
    /// The request came with the operator's token too.
    pub operator: bool,
    /// The host's id of the mailbox.
    pub mailbox_id: String,
    pub name: String,
}

/// A new app password. Its secret is known here for this one answer: no `Debug`, on purpose.
pub struct MadePassword {
    pub tag: String,
    pub name: String,
    pub address: String,
    pub secret: String,
}

pub enum PasswordError {
    Refused(crate::store::MailboxRefusal),
    /// The mail server doesn't answer now, or not in order. Nothing was made that works.
    Unavailable,
}

/// What the server does at the mail VMs for app passwords (jkbase-server `mail_vm/passwords.rs`).
#[async_trait::async_trait]
pub trait MailAccess: Send + Sync {
    /// Run it to its end: dropped halfway, the password stays in the VM until the next look at it.
    async fn add_password(&self, what: PasswordRequest) -> Result<MadePassword, PasswordError>;
    /// The store took a way into one of the project's mailboxes away: end its clients' sessions and
    /// have the VM told soon.
    fn close(&self, project_id: &str);
}

/// What the server knows of the mail VMs' versions (jkbase-server `mail_vm/forward.rs`).
#[async_trait::async_trait]
pub trait MailVersions: Send + Sync {
    /// Whether there is no other version to go to than the one the project's mail server has.
    async fn has_newest(&self, project_id: &str) -> anyhow::Result<bool>;
}

/// Whoever carries out the steps after a restore (jkbase-server `mail_vm/after_restore.rs`).
#[async_trait::async_trait]
pub trait MailRestores: Send + Sync {
    /// `Store::drop_restored_queue`, and have it done soon.
    async fn drop_queue(
        &self,
        project_id: &str,
        restored_at: u64,
        by: &str,
    ) -> anyhow::Result<crate::store::QueueDrop>;
}

/// Inputs handed to the server-provided build orchestrator for one build job.
pub struct BuildContext {
    pub project_id: String,
    pub build_id: u64,
    /// The uploaded source tree as a gzipped tar (jkbase.toml + per-target source
    /// dirs + site content; `.git`/`node_modules`/`target` excluded by the CLI).
    pub source_tar_gz: Vec<u8>,
    /// How the tenant asked this build to treat earlier builds' state.
    pub options: BuildOptions,
    /// The job's per-project deploy lock, as a witness the orchestrator checks before it
    /// promotes a build cache (P0-BC-2, see [`DeployLockWitness`]).
    pub lock: DeployLockWitness,
}

/// A tenant's per-build cache controls (`POST /projects/{id}/build?rebuild=…&no_cache=…`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildOptions {
    /// Build every target in a VM even when an identical earlier build could be reused
    /// (`jkbase deploy --rebuild`). Fresh artifacts still refresh the reuse cache.
    pub rebuild: bool,
    /// Build cold (`jkbase deploy --no-cache`, design D8): everything `rebuild` does, and each
    /// target's persistent build cache (a language warm cache or a Dockerfile layer cache) is
    /// deleted before its build VM attaches it. What this build captures is kept as usual.
    pub no_cache: bool,
}

impl BuildOptions {
    /// Whether per-target build reuse is skipped: asked for, or implied by `no_cache` (a reused
    /// artifact would skip the cold build the tenant asked for).
    pub fn skip_reuse(&self) -> bool {
        self.rebuild || self.no_cache
    }
}

/// Runtime proof that a build job's per-project deploy lock is still held.
///
/// P0-BC-2: the deploy lock is what serializes `DELETE /projects/{id}` (409 while it is held)
/// against a build, so a build cache can only be promoted into `buildcache/{id}/` while the lock
/// is held — never after the project could have been deleted and its slug re-registered. The
/// orchestrator promotes from inside the lock-holding task; it checks [`Self::is_held`] at the
/// promotion and drops the cache if not, so a future refactor that detaches promotion from the
/// job fails closed (cold build) instead of crossing a slug reuse. The project generation
/// (`Store::project_generation`) is the second, independent check.
#[derive(Clone, Debug)]
pub struct DeployLockWitness(std::sync::Weak<()>);

impl DeployLockWitness {
    /// Whether the lock this witness came from is still held.
    pub fn is_held(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// A witness held for as long as the returned `Arc` lives. ONLY for harnesses that drive the
    /// orchestrator without the control API (on-box tests); a real build job's witness comes
    /// from its [`DeployLockGuard`]. Compiled only for tests (the `test-support` feature, which
    /// dependents enable from their dev-dependencies), so production code cannot forge one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn standalone() -> (Arc<()>, Self) {
        let held = Arc::new(());
        let w = Self(Arc::downgrade(&held));
        (held, w)
    }
}

/// Drives the per-target build fan-out (design §12) and returns a fully-assembled
/// artifact directory (the `_functions/*`, `_servers/*`, `*.json` layout) ready
/// for [`activate_deployment`]. Provided by the server binary, which owns
/// jkbase-orch and the jailer privilege — control has no orch dependency, exactly
/// mirroring [`DeployCallback`]. The orchestrator reports per-target progress by
/// writing the build record through its own `Store` handle (the same redb the API
/// reads), so `GET /builds/{id}` reflects live sub-status.
pub type BuildCallback = Arc<
    dyn Fn(BuildContext) -> Pin<Box<dyn Future<Output = anyhow::Result<PathBuf>> + Send>>
        + Send
        + Sync,
>;

/// A project's per-target build caches — Dockerfile layer caches (`buildcache/{id}/df-*`,
/// design §6.4) and Rust compile caches (`cc-*`). They are rebuildable, so a kept one must never
/// cost the tenant a write: when the storage cap would refuse a deploy that fits without them,
/// activation drops them all and the deploy goes ahead (the object store and data-disk sizing
/// shed them the same way). Provided by the server, which owns their per-cache locks.
pub trait LayerCaches: Send + Sync {
    /// What they count toward the project's storage footprint: the allocated bytes of each
    /// image and its record, as `jkbase_common::storage` counts every build-cache file.
    fn footprint_bytes(&self, project_id: &str) -> u64;
    /// Delete them all, each under its per-cache lock. Returns how many were deleted.
    fn drop_all<'a>(
        &'a self,
        project_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>>;
    /// Delete those no build is using, never waiting for one that is: its promotion keeps it
    /// only if it fits the quota, so skipping it never lets it outlive the shed in a quota it
    /// busts (a write it still blocks is refused, never let through). For
    /// callers that must not stall behind a build — an object write, a VM wake. Returns how many
    /// were deleted.
    fn drop_idle<'a>(
        &'a self,
        project_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = usize> + Send + 'a>>;
}

pub type RoutingTable = Arc<tokio::sync::RwLock<std::collections::HashMap<String, String>>>;
/// host-key → owner/site, mirror of all Active domains (see jkbase-proxy::DomainMap).
pub type DomainMap = Arc<tokio::sync::RwLock<std::collections::HashMap<String, DomainTarget>>>;
/// Fire-and-forget request to (proactively) issue a TLS cert for a verified
/// custom domain. Wired by the server to the proxy's CertManager.
pub type CertRequest = Arc<dyn Fn(String) + Send + Sync>;
/// Issuance state of a custom/wildcard host's cert, as the cert manager sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertState {
    /// Not issued yet (issuance pending / retrying).
    Missing,
    Issued,
    /// No cert serving and the cert manager STOPPED ordering: repeated failures (or the
    /// `_acme-challenge` CNAME is gone) → `retry_at: None`, re-verify to retry; or the
    /// owner's ACME order budget is spent → `retry_at: Some(unix)`, retried then.
    Failed {
        retry_at: Option<u64>,
    },
    /// Like `Failed`, but an earlier cert is still loaded and serving until it expires.
    RenewalFailed {
        retry_at: Option<u64>,
    },
}
/// Query a host's cert state (wired by the server to the proxy's CertManager).
pub type CertStatusFn = Arc<dyn Fn(&str) -> CertState + Send + Sync>;
/// Drop a released host's issued cert (resolver + on-disk cache) so a removed domain
/// stops being served and renewed. Wired by the server to the proxy's CertManager.
pub type CertRemove = Arc<dyn Fn(String) + Send + Sync>;
/// DNS read used by domain verification: `(fqdn, "TXT" | "CNAME" | "SRV" | "CAA" | "A" | "AAAA")` → the answers' data.
/// `Ok` is an AUTHORITATIVE answer (NOERROR or NXDOMAIN; possibly empty); `Err` means the
/// lookup itself failed (network, timeout, SERVFAIL) and says nothing about the tenant's
/// DNS — callers must never read it as "record absent" (the cert manager would count a
/// resolver outage against a tenant's give-up budget). Pluggable so the verification +
/// conflict logic is testable offline; defaults to DoH ([`doh_lookup`]).
pub type DnsLookup = Arc<
    dyn Fn(
            String,
            &'static str,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<String>>> + Send>>
        + Send
        + Sync,
>;

/// Whether (and how) this server can serve `*.<base>` wildcard domains.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WildcardSupport {
    /// No TLS (local dev): wildcards route on the plain-HTTP proxy port; no cert.
    PlainHttp,
    /// TLS with a DNS-01 backend: a wildcard's cert is issued through CNAME delegation
    /// of `_acme-challenge.<base>` to `<random-label>.<zone>` — a zone under the
    /// platform domain the DNS-01 backend can already write.
    Dns01 { zone: String },
    /// TLS but no DNS-01 backend: wildcard registration is REFUSED rather than
    /// half-working (a wildcard cert can't be obtained any other way).
    Unsupported,
}

pub struct AppState {
    pub store: Store,
    pub log_store: LogStore,
    pub deploy_dir: PathBuf,
    pub deploy_callback: Option<DeployCallback>,
    /// The proxy's version table: which deployment each project serves, updated at each
    /// activation's commit point and on delete/needs-redeploy. The server rebuilds it from the
    /// store at boot ([`rebuild_served_deployments`]) and shares this handle with the proxy.
    pub served_deployments: ServedDeployments,
    /// The static edge's switch, shared with the proxy. `None`: this server has no static edge.
    pub static_edge: Option<StaticEdgeSwitch>,
    /// Refusal checks run against the NEW deployment dir before the `live` swap. `None` ⇒ no
    /// server-side policy (tests without an orchestrator).
    pub deploy_precheck_callback: Option<DeployPrecheckCallback>,
    /// Tears down a deleted project's VM + IP/TAP + on-disk artifacts (mirrors
    /// `deploy_callback`). An `Err` keeps the id tombstoned and the cleanup is retried
    /// (`retry_pending_project_deletes`). `None` ⇒ no orchestrator (tests).
    pub teardown_callback: Option<TeardownCallback>,
    /// Server-provided per-target build orchestrator (mirrors `deploy_callback`).
    /// `None` disables the server-side build pipeline (`POST /build` → 501).
    pub build_callback: Option<BuildCallback>,
    /// The project's Dockerfile layer caches, which activation drops when they alone would make
    /// the storage cap refuse a deploy. `None` ⇒ no build pipeline, so no layer caches.
    pub layer_caches: Option<Arc<dyn LayerCaches>>,
    pub routing_table: Option<RoutingTable>,
    pub domain_map: Option<DomainMap>,
    pub cert_request: Option<CertRequest>,
    pub cert_status: Option<CertStatusFn>,
    pub cert_remove: Option<CertRemove>,
    /// The readable mail server names in service, shared with the proxy
    /// ([`super::load_server_names`]).
    pub mail_names: jkbase_common::mail_names::MailNames,
    /// DNS reads for TXT ownership + ACME-delegation checks (default: DoH).
    pub dns_lookup: DnsLookup,
    /// Fail-closed default [`WildcardSupport::Unsupported`]; the server sets it from
    /// its TLS config.
    pub wildcard_support: WildcardSupport,
    /// Per-tenant anti-squat / ACME-budget caps on wildcard claims.
    pub wildcard_limits: crate::store::WildcardLimits,
    /// Per-tenant ACME order budget. The server's cert manager charges it on every
    /// order; the API only reads it (re-verify refuses to re-arm past it).
    pub acme_budget: crate::store::AcmeOrderBudget,
    /// Per-tenant bound on domain verifies: each spends 1–8 outbound DNS lookups on the
    /// platform's resolver, whose throttling would push OTHER tenants' certs into backoff, and
    /// may target another tenant's pending wildcard.
    pub verify_limiter: TenantBucket,
    /// Per-tenant bound on reading backup states: each may open a project's object index.
    pub backup_limiter: TenantBucket,
    /// Per-project write gates shared with the object-store service (P0-DEL-1, see
    /// [`crate::project_gate`]): git receive-pack enters it; delete drains it before removing
    /// per-id trees. The server MUST set this to the same `Arc` it hands the object-store
    /// service, or the drain can't see that service's writers.
    pub project_gates: Arc<crate::project_gate::ProjectWriteGates>,
    /// The object-store service: evicts a deleted project's cached store, hands its slow-tier
    /// segments to the remote-delete queue before its root goes, and reports slow usage.
    /// `None` ⇒ no object-store service in this process (tests): delete then removes the root
    /// itself, and the APIs report no slow figures.
    pub objectstore: Option<Arc<dyn ObjectStoreHooks>>,
    /// Tears down live managed-DB relays on key revocation / project delete ([R5]).
    pub db_revoke_callback: Option<DbRevokeCallback>,
    /// Runs a managed-DB backup (host-relay pull → platform store). `None` ⇒ backups disabled
    /// on this server (`POST /db/backups` → 503).
    pub db_backup_callback: Option<DbBackupCallback>,
    /// Runs a managed-DB restore (host-push → in-guest untar). `None` ⇒ restore disabled.
    pub db_restore_callback: Option<DbRestoreCallback>,
    /// Proxies a console DB read/write to the in-VM DB's open loopback HTTP plane (query /
    /// schema / status). `None` ⇒ the console DB tools are disabled (`… /db/query` → 503).
    pub db_query_callback: Option<DbQueryCallback>,
    /// Drops a project's dedicated DB VM + disk (`DELETE … /db/dedicated`). `None` ⇒ 503.
    pub db_drop_callback: Option<DbDropCallback>,
    /// The off-host backup keys, the same `Arc` the backup job holds (one load, one copy of the
    /// host key). `None` ⇒ no `--backup-config`: nothing is sealed for off-host, so the slow-tier
    /// mover moves nothing.
    pub backup_keys: Option<Arc<crate::backup_keys::BackupKeys>>,
    /// How all off-host backups stand, for the operator and the check outside the server. `None`
    /// ⇒ no `--backup-config`.
    pub backup_board: Option<Arc<BackupBoard>>,
    /// Disk backups are on offer: the one switch that the API, and by its answers the CLI, the
    /// console and the estimates, go by. Only whoever runs the job that copies disks may set it:
    /// without one, nobody may turn them on, be charged, or be told that their disk is copied. That job
    /// starts only once the VMs of the server before are adopted, hence set in place.
    pub disk_backups_offered: AtomicBool,
    /// Managed mailboxes are on: this build can take mail for them (its `mailboxes` capability,
    /// docs/start-check.md), and the operator has given them memory or somebody has them already.
    /// `false` ⇒ nobody can enable or add any.
    pub mailboxes: bool,
    /// The mail servers' side of who gets into a mailbox; set once they are reachable. Not set ⇒ no
    /// app password can be made (503). Taking one away works even so: the store does that.
    pub mail_access: std::sync::OnceLock<Arc<dyn MailAccess>>,
    /// Set once whoever upgrades the mail servers is there. Not set ⇒ no upgrade can begin (503).
    pub mail_versions: std::sync::OnceLock<Arc<dyn MailVersions>>,
    /// Set once the VMs of the server before are adopted. Not set ⇒ 503.
    pub earlier_vms: std::sync::OnceLock<Arc<dyn EarlierVmsOnHost>>,
    /// Set once whoever does the steps after a restore is there. Not set ⇒ no queue is dropped (503).
    pub mail_restores: std::sync::OnceLock<Arc<dyn MailRestores>>,
    /// Who uses a disk's image; set at the start. Not set ⇒ no replaced mail disk is deleted (503).
    pub disk_users: std::sync::OnceLock<super::mailbox_disks::DiskUsers>,
    /// Whether a mail disk's restore isn't through; set at the start. Not set ⇒ any mark says so.
    pub disk_on_hold: std::sync::OnceLock<super::mailbox_disks::DiskOnHold>,
    /// Set once whoever exports mailboxes is there. Not set ⇒ no export can begin (503).
    pub mail_exports: std::sync::OnceLock<Arc<dyn super::MailExport>>,
    /// The CDN, if this server has one (`--cdn-key-file`).
    pub cdn: Option<Arc<crate::cdn::Cdn>>,
    /// How often setup links may be tried.
    pub(super) setup_limits: super::mailbox_setup::Limits,
    /// Who made accounts lately.
    pub(super) signups: super::signups::Signups,
    /// The host's memory for mail VMs, in MiB (jkbase-server `--mail-vm-budget-mib`): each plane
    /// reserves its VM's share when it is enabled. `0` ⇒ none can be.
    pub mail_vm_budget_mib: u64,
    /// The page that says how a mailbox's user gets the source of the mail server (docs/mail-source.md),
    /// checked to be a plain https URL. `None` ⇒ the setup page names none.
    pub mail_source_page: Option<String>,
    /// The plain file with the store's list of needs (docs/start-check.md), for a request that adds
    /// one. `None` (tests) ⇒ nothing that needs it can be granted.
    pub needs_file: Option<PathBuf>,
    /// The mail edge's loopback listener, where the one that runs is asked what it can do. `None` ⇒
    /// there is none to ask, and no first mailbox.
    pub mail_edge_addr: Option<String>,
    /// Platform apex (e.g. `jkbase.app`), for classifying subdomains vs custom domains.
    pub platform_domain: String,
    /// Optional platform-operator admin token (jkbase-server `--admin-token`).
    /// When `Some` and a request presents a matching `X-Admin-Token`, the quota
    /// endpoint may raise limits above defaults. `None` = no admin path at all.
    pub admin_token: Option<String>,
    /// Managed mail: where jkbase's own mail DNS records live (`m.{domain}`), the SES region, the
    /// reconciler's kick and the DKIM keygen permits. The server sets it from its flags; the
    /// default (`m.jkbase.app`, `ca-central-1`) only matters to tests.
    pub mail: crate::mail::reconcile::MailSettings,
    /// Per-project serialization for deploy/build/rollback. A plain
    /// `std::sync::Mutex` (critical sections never await) so [`DeployLockGuard`]
    /// can release on `Drop` — a panicking spawned build task can't leak the lock.
    deploy_locks: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Bounds concurrent in-flight `git-receive-pack` bodies (each buffers up to
    /// `PACK_MAX_BYTES`) so the unauthenticated-at-the-router git endpoint can't
    /// be used to OOM the shared control plane.
    pub(super) git_pack_permits: Arc<tokio::sync::Semaphore>,
    /// Projects whose git-push build was deferred because their deploy lock was held (by a
    /// build, a restart, a rollback, …); drained (rebuilding the latest tip) when it frees.
    /// Keyed by project id → the tenant that owned it at push time (re-checked under the
    /// deploy lock when the rebuild starts).
    pub(super) pending_git_pushes: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl AppState {
    pub fn new(store: Store, log_store: LogStore, deploy_dir: PathBuf) -> Self {
        Self {
            store,
            log_store,
            deploy_dir,
            deploy_callback: None,
            served_deployments: ServedDeployments::default(),
            static_edge: None,
            deploy_precheck_callback: None,
            teardown_callback: None,
            build_callback: None,
            layer_caches: None,
            routing_table: None,
            domain_map: None,
            cert_request: None,
            cert_status: None,
            cert_remove: None,
            mail_names: Default::default(),
            dns_lookup: Arc::new(|name, rtype| Box::pin(doh_lookup(name, rtype))),
            wildcard_support: WildcardSupport::Unsupported,
            wildcard_limits: crate::store::WildcardLimits::default(),
            acme_budget: crate::store::AcmeOrderBudget::default(),
            verify_limiter: TenantBucket::new(20, 6),
            backup_limiter: TenantBucket::new(60, 1),
            project_gates: Arc::new(crate::project_gate::ProjectWriteGates::default()),
            objectstore: None,
            db_revoke_callback: None,
            db_backup_callback: None,
            db_restore_callback: None,
            db_query_callback: None,
            db_drop_callback: None,
            backup_keys: None,
            backup_board: None,
            disk_backups_offered: AtomicBool::new(false),
            mail_access: Default::default(),
            mail_versions: Default::default(),
            mail_restores: Default::default(),
            earlier_vms: Default::default(),
            disk_users: Default::default(),
            disk_on_hold: Default::default(),
            mail_exports: Default::default(),
            cdn: None,
            setup_limits: Default::default(),
            signups: Default::default(),
            mailboxes: false,
            mail_vm_budget_mib: 0,
            mail_source_page: None,
            needs_file: None,
            mail_edge_addr: None,
            platform_domain: "jkbase.app".to_string(),
            admin_token: None,
            mail: crate::mail::reconcile::MailSettings::new("m.jkbase.app", "ca-central-1")
                .expect("static default mail settings are valid"),
            deploy_locks: std::sync::Mutex::new(std::collections::HashSet::new()),
            git_pack_permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_PACKS)),
            pending_git_pushes: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// True if the request carries a valid platform-admin token. Always false
    /// unless the server was started with `--admin-token`, so a tenant can never
    /// self-elevate above the platform default quotas.
    pub(super) fn is_admin_request(&self, headers: &axum::http::HeaderMap) -> bool {
        let Some(configured) = self.admin_token.as_deref() else {
            return false;
        };
        let Some(presented) = headers.get("x-admin-token").and_then(|v| v.to_str().ok()) else {
            return false;
        };
        ct_eq(configured.as_bytes(), presented.as_bytes())
    }
}

/// Length-checked constant-time byte comparison, so a near-miss admin token isn't
/// distinguishable by how long the comparison takes.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// RAII guard for the per-project deploy/build/rollback lock. Acquiring fails if
/// the project is already locked; the guard releases the lock on `Drop` —
/// including when the holder unwinds. That matters most for the build path, which
/// moves the guard into a detached task running a multi-minute, attacker-
/// influenced fan-out: a panic there must not wedge the project forever.
pub(super) struct DeployLockGuard {
    state: Arc<AppState>,
    id: String,
    /// Dropped with the guard: every [`DeployLockWitness`] it handed out then reads unheld.
    held: Arc<()>,
}

/// Why [`DeployLockGuard::try_acquire`] refused.
pub(super) enum LockRefused {
    /// A deploy/build/rollback/delete already holds the lock (409).
    Busy,
    /// Under the lock the project no longer exists, or is no longer `owner`'s (404). Nothing
    /// may be built or deployed for it: that would recreate per-id state for a deleted project
    /// — or, once the id is re-registered, write into ANOTHER tenant's project.
    Gone,
    /// The store couldn't be read to tell (500; fail closed).
    Store(String),
}

impl DeployLockGuard {
    /// Lock `id` for work on the project as `owner` owns it. The project row is re-read UNDER
    /// the lock: delete tombstones the row while holding this same lock, so a holder that sees
    /// it here, owned by `owner`, knows no delete (and no re-registration by another tenant)
    /// can land until it releases. An ownership check made before acquiring is not enough.
    pub(super) fn try_acquire(
        state: &Arc<AppState>,
        id: &str,
        owner: &str,
    ) -> Result<Self, LockRefused> {
        Self::try_acquire_project(state, id, owner).map(|(guard, _)| guard)
    }

    /// [`Self::try_acquire`], with the row as read under the lock. An activation must start from
    /// this one: undoing a refusal goes back to its version, and a copy from before the lock may
    /// name one that another deploy has since replaced.
    pub(super) fn try_acquire_project(
        state: &Arc<AppState>,
        id: &str,
        owner: &str,
    ) -> Result<(Self, Project), LockRefused> {
        let guard = Self::lock(state, id).ok_or(LockRefused::Busy)?;
        match state.store.get_project(id) {
            Ok(Some(p)) if p.tenant_id.as_deref() == Some(owner) => Ok((guard, p)),
            Ok(_) => Err(LockRefused::Gone), // guard drops ⇒ lock released
            Err(e) => Err(LockRefused::Store(e.to_string())),
        }
    }

    /// Lock a deleted (tombstoned) id for its cleanup retry: there is no row to check, and
    /// none can reappear while the tombstone stands.
    pub(super) fn try_acquire_for_cleanup(state: &Arc<AppState>, id: &str) -> Option<Self> {
        Self::lock(state, id)
    }

    fn lock(state: &Arc<AppState>, id: &str) -> Option<Self> {
        let mut locks = state.deploy_locks.lock().unwrap_or_else(|p| p.into_inner());
        if locks.insert(id.to_string()) {
            Some(Self {
                state: state.clone(),
                id: id.to_string(),
                held: Arc::new(()),
            })
        } else {
            None
        }
    }

    /// Whether anything holds `id`'s lock now.
    pub(super) fn is_held(state: &AppState, id: &str) -> bool {
        let locks = state.deploy_locks.lock().unwrap_or_else(|p| p.into_inner());
        locks.contains(id)
    }

    /// A witness that reads held exactly as long as this guard lives (P0-BC-2).
    pub(super) fn witness(&self) -> DeployLockWitness {
        DeployLockWitness(Arc::downgrade(&self.held))
    }
}

impl LockRefused {
    /// The HTTP response for a refusal; `busy` is the 409 message for this caller.
    pub(super) fn into_response(self, id: &str, busy: &str) -> Response {
        let (code, error) = match self {
            LockRefused::Busy => (StatusCode::CONFLICT, busy.to_string()),
            LockRefused::Gone => (StatusCode::NOT_FOUND, format!("project '{id}' not found")),
            LockRefused::Store(e) => (StatusCode::INTERNAL_SERVER_ERROR, e),
        };
        (code, Json(ErrorResponse { error })).into_response()
    }
}

impl Drop for DeployLockGuard {
    fn drop(&mut self) {
        let mut locks = self
            .state
            .deploy_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        locks.remove(&self.id);
        drop(locks);
        // Whatever held the lock, a push may have been waiting for it.
        drain_pending_git_push(&self.state, &self.id);
    }
}
