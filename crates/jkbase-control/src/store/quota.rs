//! Quotas: per-project limits (incl. build limits), per-project L4 egress limits,
//! per-tenant limits, and the enforcement status.

use super::*;

/// A per-project override of the L4 egress ceilings, for a workload the platform defaults were not
/// sized for.
///
/// **Which field can actually help, and which cannot.** Effective egress toward one destination is
/// `min(per_source_bps, per_victim_bps)`, and `per_victim_bps` is the platform-wide third-party
/// bound (1 MiB/s). So `per_source_bps` is **restriction-only**: setting it ABOVE the platform
/// victim bound changes nothing observable, because the backstop binds first. That is not a defect
/// — it is exactly why a grant cannot widen third-party exposure — but an operator who expects it
/// to raise per-client throughput will grant it, see no change, and reach for `per_victim_bps`,
/// which is the one number that widens exposure for every victim on the platform. Don't.
///
/// The field a grant can meaningfully raise is `per_project_bps`: the project's TOTAL egress
/// across all destinations. That is breadth, not concentration — how many clients a tenant can
/// serve at the per-victim ceiling, never how hard any one of them can be hit.
///
/// Every field is optional and layered over the platform default individually: a partial override
/// must not silently zero a field it didn't mention, because a zero-rate bucket admits nothing and
/// the failure would look like total packet loss rather than a config error.
///
/// **This cannot widen what a THIRD PARTY receives.** Every reply still passes the platform victim
/// backstop (`L4PlaneLimits::per_victim_bps`) after these, so raising a project's numbers alone
/// changes only how that project's own budget is divided. Moving the third-party bound is a
/// separate, deliberate platform-operator action.
///
/// Platform-admin-set only (`X-Admin-Token`), for the obvious reason: a tenant able to write its
/// own limits would write infinity.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct L4EgressLimits {
    /// Egress toward any ONE destination IP, per port (bytes/sec).
    #[serde(default)]
    pub per_source_bps: Option<u64>,
    /// Burst for the above (bytes).
    #[serde(default)]
    pub per_source_burst: Option<u64>,
    /// The project's total L4 egress across all its ports (bytes/sec).
    #[serde(default)]
    pub per_project_bps: Option<u64>,
}

/// Per-project resource limits. Absent override -> [`DEFAULT_QUOTA`].
///
/// A stored override is SPARSE (see [`Store::update_quota`]): a cap equal to the platform default
/// is left out of the row, and a missing field reads back as the default of the running
/// server. So a project follows the default on every cap nobody moved off it, and a later
/// change of a default reaches it. A full row froze every cap at the default of the day it
/// was written: raising the build default 200 -> 1000 would have skipped every project with
/// an override for anything else (an owner's storage cap, an operator's build memory).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct QuotaLimits {
    #[serde(default = "default_storage_bytes_max")]
    pub storage_bytes_max: u64,
    #[serde(default = "default_bandwidth_bytes_per_month")]
    pub bandwidth_bytes_per_month: u64,
    /// Server-side build-VM seconds per UTC month. `#[serde(default)]` so quota
    /// overrides stored before build metering existed still deserialize.
    #[serde(default = "default_build_seconds_per_month")]
    pub build_seconds_per_month: u64,
    /// Maximum number of objects (files) across all buckets for this project.
    /// `#[serde(default)]` so overrides stored before this field existed still
    /// deserialize with the platform default.
    #[serde(default = "default_max_objects")]
    pub max_objects: u64,
    /// Maximum number of buckets for this project.
    #[serde(default = "default_max_buckets")]
    pub max_buckets: u64,
    /// Guest RAM (MiB) for this project's build VMs. `None` = the host's default
    /// (`BuildDeps::mem_size_mib`, box-tunable), which is why this is an `Option` and not a
    /// value clamped to a default here: the control plane doesn't know the host's size.
    /// Platform-admin-only to raise or set (a tenant write carrying it is refused), because
    /// it spends shared host RAM; bounded by [`BUILD_MEM_MIB_MIN`]..=[`BUILD_MEM_MIB_MAX`]
    /// at the API and by the host's build-memory budget at build time. `#[serde(default)]`
    /// so overrides stored before this field existed deserialize as "host default".
    #[serde(default)]
    pub build_mem_mib: Option<u32>,
    /// Wall-clock cap (seconds) on each of this project's build VMs. `None` = the host's
    /// default (`BuildDeps::timeout`). Same rules as `build_mem_mib`: admin-only, bounded by
    /// [`BUILD_TIMEOUT_SECS_MIN`]..=[`BUILD_TIMEOUT_SECS_MAX`] at the API. Only the offline
    /// time grows: the network window (`fetch_deadline`) is host-wide and never per project.
    #[serde(default)]
    pub build_timeout_secs: Option<u32>,
    /// vCPUs (and the matching `cpu.max` share) for this project's build VMs. `None` = the
    /// host's default. Admin-only, bounded by [`BUILD_VCPUS_MIN`]..=[`BUILD_VCPUS_MAX`]. Not
    /// admitted against a host CPU budget (RAM is the admitted resource): an oversubscribed
    /// CPU slows builds but can't take the host down, and the grant is the operator's call.
    #[serde(default)]
    pub build_vcpus: Option<u32>,
    /// Managed mail: the daily send ceiling, in recipients (§4(f)). Warm-up climbs to it from
    /// [`crate::mail::policy::DEFAULT_DAILY_CAP`]; only an admin raises it (it spends the shared
    /// provider account's reputation and quota).
    #[serde(default = "default_mail_sent_per_day")]
    pub mail_sent_per_day: u64,
    /// Managed mail: bytes this project may have queued in the edge's spool at once.
    #[serde(default = "default_mail_queued_bytes_max")]
    pub mail_queued_bytes_max: u64,
    /// Managed mail: inbound recipients this project may accept per UTC day (M4, §4(b)). Past
    /// it RCPT answers 452, so the sender retries tomorrow; nothing is accepted then dropped.
    #[serde(default = "default_mail_received_per_day")]
    pub mail_received_per_day: u64,
    /// Slow storage tier: bytes this project may hold there, early-deleted bytes still inside
    /// their 30-day minimum included. `0` (the default) = the slow tier is off for the project:
    /// it is granted per project by the platform admin only, both because the bytes cost us at a
    /// provider and because a fresh project must not get a fresh slow allowance (the delete-and-
    /// recreate loop the early-deletion ledger exists for).
    #[serde(default)]
    pub slow_storage_bytes_max: u64,
    /// Slow storage tier: bytes per UTC month this project may fetch from the provider (provider
    /// bytes, not client bytes). Past it, slow reads are refused until the month resets. `0` (the
    /// default) = none. Admin-only, like `slow_storage_bytes_max`.
    #[serde(default)]
    pub slow_read_bytes_per_month: u64,
    /// Public files address: requests a second, with ten times as many at once after a quiet
    /// spell. `None` = the address's default. Admin-only (it spends what every project shares on
    /// this host), bounded by `1..=`[`FILES_REQUESTS_PER_SEC_MAX`] at the API.
    #[serde(default)]
    pub files_requests_per_sec: Option<u32>,
    /// Public files address: downloads at once. `None` = the address's default. Admin-only,
    /// bounded by `1..=`[`FILES_DOWNLOADS_MAX`] at the API.
    #[serde(default)]
    pub files_downloads: Option<u32>,
}

/// Most requests a second an override may set — a sanity ceiling against a typo.
pub const FILES_REQUESTS_PER_SEC_MAX: u32 = 50_000;
/// Most downloads at once an override may set: all the host has. A project still holds only the
/// same part of its limit as is free of the host's total, so at most half of it.
pub const FILES_DOWNLOADS_MAX: u32 = 8192;

/// Smallest build-VM RAM an override may set: below this the build kernel + jkbuild +
/// any real toolchain can't run, so a lower value is a typo, not a choice.
pub const BUILD_MEM_MIB_MIN: u32 = 1024;
/// Largest build-VM RAM an override may set — a sanity ceiling against a typo'd extra
/// digit. The host additionally refuses a size above its own build-memory budget.
pub const BUILD_MEM_MIB_MAX: u32 = 32768;

/// The host's default build-VM timeout: what a project without an override gets. Sized for an
/// ordinary Rust project's cold build on busy spinning disks, not on an idle host. It must cover
/// the fixed costs before COMPILE too: a build that uses the whole network window (600 s) and
/// the longest cache capture (240 s) still has 900 s left to compile. It is also about how long
/// one default VM holds its RAM reservation, so how long the next build in line may wait for it.
/// Disk is held per job, so for longer: a job of many targets keeps slots until it runs out of
/// targets or build minutes.
pub const BUILD_TIMEOUT_SECS_DEFAULT: u32 = 1800;
/// Shortest build-VM timeout an override may set: the host default. An override exists to
/// give a long (offline) build more time, never less than every other project gets. One stored
/// below it (from when the default was lower) runs at the default.
pub const BUILD_TIMEOUT_SECS_MIN: u32 = BUILD_TIMEOUT_SECS_DEFAULT;
/// Longest build-VM timeout an override may set. A long build holds its RAM reservation and a
/// job slot the whole time, so this also bounds how long the host's build-memory budget makes
/// a waiter wait (the host sizes that wait from this constant).
pub const BUILD_TIMEOUT_SECS_MAX: u32 = 3600;
/// Fewest build-VM vCPUs an override may set.
pub const BUILD_VCPUS_MIN: u32 = 1;
/// Most build-VM vCPUs an override may set — a sanity ceiling against a typo.
pub const BUILD_VCPUS_MAX: u32 = 16;

/// 1000 build-minutes/month. Billing is wall clock per build VM, one VM per target, and a
/// Rust target takes ~6–9 min: at the old 200 a two-target Rust app got ~12 deploys a month
/// (plotweb was blocked by it on 2026-12-12).
const DEFAULT_BUILD_SECONDS_PER_MONTH: u64 = 1000 * 60;
fn default_build_seconds_per_month() -> u64 {
    DEFAULT_BUILD_SECONDS_PER_MONTH
}

const DEFAULT_MAIL_SENT_PER_DAY: u64 = crate::mail::policy::DEFAULT_DAILY_CAP;
fn default_mail_sent_per_day() -> u64 {
    DEFAULT_MAIL_SENT_PER_DAY
}

const DEFAULT_MAIL_QUEUED_BYTES_MAX: u64 = 256 * 1024 * 1024;
fn default_mail_queued_bytes_max() -> u64 {
    DEFAULT_MAIL_QUEUED_BYTES_MAX
}

const DEFAULT_MAIL_RECEIVED_PER_DAY: u64 = 2000;
fn default_mail_received_per_day() -> u64 {
    DEFAULT_MAIL_RECEIVED_PER_DAY
}

pub(super) const DEFAULT_MAX_OBJECTS: u64 = 1_000_000;
fn default_max_objects() -> u64 {
    DEFAULT_MAX_OBJECTS
}

pub(super) const DEFAULT_MAX_BUCKETS: u64 = 100;
fn default_max_buckets() -> u64 {
    DEFAULT_MAX_BUCKETS
}

const DEFAULT_STORAGE_BYTES_MAX: u64 = 16 * 1024 * 1024 * 1024; // 16 GiB
fn default_storage_bytes_max() -> u64 {
    DEFAULT_STORAGE_BYTES_MAX
}

const DEFAULT_BANDWIDTH_BYTES_PER_MONTH: u64 = 100 * 1024 * 1024 * 1024; // 100 GiB/month
fn default_bandwidth_bytes_per_month() -> u64 {
    DEFAULT_BANDWIDTH_BYTES_PER_MONTH
}

pub const DEFAULT_QUOTA: QuotaLimits = QuotaLimits {
    storage_bytes_max: DEFAULT_STORAGE_BYTES_MAX,
    bandwidth_bytes_per_month: DEFAULT_BANDWIDTH_BYTES_PER_MONTH,
    build_seconds_per_month: DEFAULT_BUILD_SECONDS_PER_MONTH,
    max_objects: DEFAULT_MAX_OBJECTS,
    max_buckets: DEFAULT_MAX_BUCKETS,
    build_mem_mib: None,
    build_timeout_secs: None,
    build_vcpus: None,
    mail_sent_per_day: DEFAULT_MAIL_SENT_PER_DAY,
    mail_queued_bytes_max: DEFAULT_MAIL_QUEUED_BYTES_MAX,
    mail_received_per_day: DEFAULT_MAIL_RECEIVED_PER_DAY,
    slow_storage_bytes_max: 0,
    slow_read_bytes_per_month: 0,
    files_requests_per_sec: None,
    files_downloads: None,
};

/// Enforcement state for a project. Source of truth for the wake gate, so a
/// racing wake is refused even mid-hibernate. Written before hibernation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuotaStatus {
    pub project_id: String,
    pub bandwidth_blocked: bool,
    pub blocked_reason: Option<String>,
    /// Epoch secs the block was set.
    pub blocked_at: u64,
    /// `month_start_epoch` that triggered the block; used to clear on rollover.
    pub blocked_month: u64,
}

/// Per-tenant resource limits. Absent override -> [`DEFAULT_TENANT_QUOTA`]. The
/// platform's first tenant-scoped quota (every other quota is per-project).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TenantQuotaLimits {
    /// Max number of the tenant's projects that may be held warm SIMULTANEOUSLY by
    /// managed-DB reach-plane relays (external DB connections). Bounds a tenant's
    /// host footprint so one idle DB connection per project can't pin every VM
    /// warm. The in-VM app->DB loopback path is unaffected (it never registers a
    /// relay). `#[serde(default)]` so overrides stored before this field existed
    /// still deserialize with the platform default.
    #[serde(default = "default_warm_vm_max")]
    pub warm_vm_max: u32,
    /// Max TOTAL live managed-DB relays the tenant may hold across ALL its projects.
    /// `warm_vm_max` bounds distinct warm *projects*, but each may hold up to the
    /// per-project relay cap, so `warm_vm_max * per_project` relays could fill the
    /// global pool and starve other tenants; this bounds the tenant's total slice of
    /// it directly. `#[serde(default)]` for pre-existing overrides. Raise this together
    /// with `warm_vm_max` when granting a bigger tenant more warm projects.
    #[serde(default = "default_warm_relay_max")]
    pub warm_relay_max: u32,
    /// How many projects the tenant may have when it creates another ([`super::ProjectUse`]).
    /// Checked at creation alone: a tenant over it keeps every project it has, and they go on
    /// deploying and waking. Only an admin sets it, up or down.
    #[serde(default = "default_projects_max")]
    pub projects_max: u32,
}

const DEFAULT_WARM_VM_MAX: u32 = 16;
fn default_warm_vm_max() -> u32 {
    DEFAULT_WARM_VM_MAX
}

/// Default per-tenant relay cap: a quarter of the edge's 1024-relay global pool, so at
/// least four tenants can be maxed at once, with ample headroom over `warm_vm_max` (16)
/// warm projects (~16 relays/project). Conceptually paired with the edge caps in
/// `jkbase-server`'s `ProxyConfig` (`db_max_concurrent` / `db_max_per_project`).
const DEFAULT_WARM_RELAY_MAX: u32 = 256;
fn default_warm_relay_max() -> u32 {
    DEFAULT_WARM_RELAY_MAX
}

/// Every project holds a VM address slot on its host from its first deploy until it is deleted,
/// asleep or not, and a host has a fixed number of them.
const DEFAULT_PROJECTS_MAX: u32 = 20;
fn default_projects_max() -> u32 {
    DEFAULT_PROJECTS_MAX
}

pub const DEFAULT_TENANT_QUOTA: TenantQuotaLimits = TenantQuotaLimits {
    warm_vm_max: DEFAULT_WARM_VM_MAX,
    warm_relay_max: DEFAULT_WARM_RELAY_MAX,
    projects_max: DEFAULT_PROJECTS_MAX,
};

/// `limits` as a JSON object without the fields equal to `defaults`'. Every field of
/// [`QuotaLimits`] and [`TenantQuotaLimits`] reads back a missing key as its default, so the
/// round trip is exact today and follows the default tomorrow.
fn sparse_override<T: Serialize>(limits: &T, defaults: &T) -> Result<serde_json::Value> {
    let mut row = serde_json::to_value(limits)?;
    let defaults = serde_json::to_value(defaults)?;
    if let (Some(row), Some(defaults)) = (row.as_object_mut(), defaults.as_object()) {
        row.retain(|key, value| defaults.get(key) != Some(value));
    }
    Ok(row)
}

/// Write the project's override, sparse (see [`QuotaLimits`]).
fn put_quota_in(
    txn: &redb::WriteTransaction,
    project_id: &str,
    limits: &QuotaLimits,
) -> Result<()> {
    let row = serde_json::to_vec(&sparse_override(limits, &DEFAULT_QUOTA)?)?;
    txn.open_table(QUOTAS)?.insert(project_id, row.as_slice())?;
    Ok(())
}

/// The tenant's effective limits, read inside `txn`.
pub(super) fn tenant_quota_in(
    txn: &impl txn::ReadTxn,
    tenant_id: &str,
) -> Result<TenantQuotaLimits> {
    match txn.read_table(TENANT_QUOTAS)?.get(tenant_id)? {
        Some(data) => Ok(serde_json::from_slice(data.value())?),
        None => Ok(DEFAULT_TENANT_QUOTA),
    }
}

impl Store {
    // -- Quotas --

    /// Store `limits` as the project's override, whatever it was.
    ///
    /// Tests only: limits merged from a row read earlier would undo whatever was written since
    /// (an operator's grant, by its owner's request). [`Self::update_quota`] can't.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_quota(&self, project_id: &str, limits: &QuotaLimits) -> Result<()> {
        let txn = self.db.begin_write()?;
        put_quota_in(&txn, project_id, limits)?;
        txn.commit()?;
        Ok(())
    }

    /// Set the project's limits to `change` of its current ones, if there is such a project and
    /// `may` allows it (else `None`, and nothing is written). All in one transaction: two changes at
    /// once, each of its own limits, both hold, and none leaves a row behind for a project deleted
    /// meanwhile, which the next one of that name would get. Returns the new limits.
    ///
    /// Stored SPARSE: every field equal to [`DEFAULT_QUOTA`] (a `None` build-VM override
    /// included) is left out, so it keeps following the default when that changes (see
    /// [`QuotaLimits`]). The row still exists, so `get_quota_override` reports an override even
    /// when every cap equals the default.
    /// The trade-off: a value set to exactly today's default can't be pinned. An owner's
    /// limit at the default rises with it, and an operator's grant at the default falls
    /// with it; set a value off the default to fix it in place.
    pub fn update_quota(
        &self,
        project_id: &str,
        may: impl FnOnce(&Project) -> bool,
        change: impl FnOnce(&QuotaLimits) -> QuotaLimits,
    ) -> Result<Option<QuotaLimits>> {
        let txn = self.db.begin_write()?;
        let project: Project = match txn.open_table(PROJECTS)?.get(project_id)? {
            Some(data) => serde_json::from_slice(data.value())?,
            None => return Ok(None),
        };
        if !may(&project) {
            return Ok(None);
        }
        // An unreadable row is an error, not the defaults: they would claw back a grant.
        let current = match txn.open_table(QUOTAS)?.get(project_id)? {
            Some(data) => serde_json::from_slice(data.value())?,
            None => DEFAULT_QUOTA,
        };
        let limits = change(&current);
        put_quota_in(&txn, project_id, &limits)?;
        txn.commit()?;
        Ok(Some(limits))
    }

    pub fn get_quota_override(&self, project_id: &str) -> Result<Option<QuotaLimits>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(QUOTAS)?;
        match table.get(project_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// The project's effective limits: its override, else [`DEFAULT_QUOTA`].
    pub fn get_quota(&self, project_id: &str) -> Result<QuotaLimits> {
        Ok(self
            .get_quota_override(project_id)?
            .unwrap_or(DEFAULT_QUOTA))
    }

    /// The project's storage quota in bytes, the ceiling for its data disk. A store error falls
    /// back to the platform default quota.
    pub fn storage_cap_bytes(&self, project_id: &str) -> u64 {
        self.get_quota(project_id)
            .map(|q| q.storage_bytes_max)
            .unwrap_or(DEFAULT_QUOTA.storage_bytes_max)
    }

    /// Every project's override, by project id. A row that can't be read is an error of its own:
    /// the others still count.
    pub fn list_quota_overrides(&self) -> Result<Vec<(String, Result<QuotaLimits>)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(QUOTAS)?;
        let mut all = Vec::new();
        for entry in table.iter()? {
            let (key, value) = entry?;
            let limits = serde_json::from_slice(value.value()).map_err(Into::into);
            all.push((key.value().to_string(), limits));
        }
        Ok(all)
    }

    pub fn remove_quota(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(QUOTAS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    // -- Per-project L4 egress limits --

    pub fn set_l4_egress_limits(&self, project_id: &str, limits: &L4EgressLimits) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(L4_EGRESS_LIMITS)?;
            let bytes = serde_json::to_vec(limits)?;
            table.insert(project_id, bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// The project's override, or `None` when it has never been given one. Callers layer this over
    /// the platform defaults field-by-field rather than substituting wholesale — see
    /// [`L4EgressLimits`].
    pub fn get_l4_egress_limits(&self, project_id: &str) -> Result<Option<L4EgressLimits>> {
        let txn = self.db.begin_read()?;
        let table = match txn.open_table(L4_EGRESS_LIMITS) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };
        match table.get(project_id)? {
            Some(v) => Ok(serde_json::from_slice(v.value()).ok()),
            None => Ok(None),
        }
    }

    pub fn remove_l4_egress_limits(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(L4_EGRESS_LIMITS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    // -- Per-tenant quotas --

    /// Set the tenant's limits to `change` of its current ones, read in the same transaction: two
    /// changes at once, each of its own limit, both hold. Stored sparse, as [`Self::update_quota`]
    /// does: a limit left at the default follows it. Returns the new limits.
    pub fn update_tenant_quota(
        &self,
        tenant_id: &str,
        change: impl FnOnce(TenantQuotaLimits) -> TenantQuotaLimits,
    ) -> Result<TenantQuotaLimits> {
        let txn = self.db.begin_write()?;
        let limits = change(tenant_quota_in(&*txn, tenant_id)?);
        let row = serde_json::to_vec(&sparse_override(&limits, &DEFAULT_TENANT_QUOTA)?)?;
        txn.open_table(TENANT_QUOTAS)?
            .insert(tenant_id, row.as_slice())?;
        txn.commit()?;
        Ok(limits)
    }

    pub fn get_tenant_quota_override(&self, tenant_id: &str) -> Result<Option<TenantQuotaLimits>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(TENANT_QUOTAS)?;
        match table.get(tenant_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// The tenant's effective limits: its override, else [`DEFAULT_TENANT_QUOTA`].
    pub fn get_tenant_quota(&self, tenant_id: &str) -> Result<TenantQuotaLimits> {
        Ok(self
            .get_tenant_quota_override(tenant_id)?
            .unwrap_or(DEFAULT_TENANT_QUOTA))
    }

    pub fn remove_tenant_quota(&self, tenant_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(TENANT_QUOTAS)?;
            table.remove(tenant_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    // -- Quota status (enforcement state) --

    pub fn save_quota_status(&self, status: &QuotaStatus) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(QUOTA_STATUS)?;
            let data = serde_json::to_vec(status)?;
            table.insert(status.project_id.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_quota_status(&self, project_id: &str) -> Result<Option<QuotaStatus>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(QUOTA_STATUS)?;
        match table.get(project_id)? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    pub fn remove_quota_status(&self, project_id: &str) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(QUOTA_STATUS)?;
            table.remove(project_id)?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }
}
