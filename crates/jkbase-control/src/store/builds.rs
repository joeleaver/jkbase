//! Build records: per-target status and the build history.

use super::*;

/// Lifecycle phase of a build job, or of one of its per-target sub-builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BuildPhase {
    /// Accepted, not yet started.
    Queued,
    /// Source unpacked; per-target build VMs running (or assembling).
    Building,
    /// All targets built and the artifacts activated via the deploy tail.
    Succeeded,
    /// A target failed, timed out, or crashed — the whole build failed (atomic).
    Failed,
}

/// Which kind of deploy target a sub-build produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Function,
    Server,
    /// A static build target: the build VM runs a buildpack that produces a static
    /// tree (e.g. `trunk build` → `dist/`), and the host serves that tree as site
    /// content via `[hosting]`/`[sites]` — no runnable server process. The build
    /// output is a plain `static.tar.gz` the host untars into the staged site
    /// location, NOT a server manifest or a wasm function.
    Static,
}

/// Per-target status within a build job. One build VM fans out per target
/// (design §12); this records that VM's progress and outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildTargetStatus {
    pub name: String,
    pub kind: TargetKind,
    pub phase: BuildPhase,
    /// Human-readable detail: the build VM outcome, exit code, or failure reason.
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub cache_hit: bool,
    #[serde(default)]
    pub started_at: Option<u64>,
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// `sha256:…` of the toolchain image this target built with (provenance).
    #[serde(default)]
    pub builder_digest: Option<String>,
    /// Platform-computed cache key (toolchain + lockfile + source digests).
    #[serde(default)]
    pub cache_key: Option<String>,
    /// Resolved source commit when the build came via git-push; else `None`.
    #[serde(default)]
    pub source_commit: Option<String>,
    /// Per-phase wall-clock timings reported by the in-VM lifecycle
    /// (`detect`/`fetch`/`compile`/`export`), in milliseconds.
    #[serde(default)]
    pub duration_breakdown_ms: std::collections::BTreeMap<String, u64>,
}

/// One server-side build job: the `POST /build` intake fans out per-target build
/// VMs, collects artifacts, and (on success) hands them to the deploy tail. The
/// record is persisted independent of `log_shipper` so `GET /builds/{id}` can
/// surface terminal status, per-target sub-status, the captured log tail, and
/// per-phase timings. `build_id` is a per-project monotonic sequence; the on-disk
/// key zero-pads it so builds sort by recency within a project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildRecord {
    pub project_id: String,
    pub build_id: u64,
    pub phase: BuildPhase,
    #[serde(default)]
    pub targets: Vec<BuildTargetStatus>,
    /// Captured tail of the combined build log.
    #[serde(default)]
    pub log_tail: String,
    /// Per-phase wall-clock timings (e.g. `fanout`, `activate`) in milliseconds.
    #[serde(default)]
    pub phase_timings_ms: std::collections::BTreeMap<String, u64>,
    /// Set once a successful build activates a deployment.
    #[serde(default)]
    pub deployed_version: Option<u64>,
    /// Set on failure: the terminal error summary.
    #[serde(default)]
    pub error: Option<String>,
    /// Resolved source commit when the build came via git-push; else `None`.
    #[serde(default)]
    pub source_commit: Option<String>,
    /// The wall-clock cap (seconds) each of this build's VMs runs under: the host default or
    /// the project's admin-set `build_timeout_secs`. Set by the orchestrator once the build
    /// starts, so `jkbase deploy` can poll for as long as the build may really run. `None`
    /// before that, and from a server that predates the field.
    #[serde(default)]
    pub build_timeout_secs: Option<u32>,
    /// What the tenant should know about a build that succeeded anyway: e.g. its layer caches
    /// were dropped to fit the storage quota. Empty from a server that predates the field.
    #[serde(default)]
    pub notes: Vec<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

impl Store {
    // -- Builds --

    // Zero-padded so the compound key sorts by build_id within a project.
    fn build_key(project_id: &str, build_id: u64) -> String {
        format!("{project_id}:{build_id:020}")
    }

    /// The next build id for a project: one past the highest existing id. Safe
    /// because `POST /build` serializes per project via the deploy lock.
    pub fn next_build_id(&self, project_id: &str) -> Result<u64> {
        Ok(self
            .list_builds(project_id)?
            .first()
            .map(|b| b.build_id)
            .unwrap_or(0)
            + 1)
    }

    pub fn save_build(&self, rec: &BuildRecord) -> Result<()> {
        let key = Self::build_key(&rec.project_id, rec.build_id);
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(BUILDS)?;
            let data = serde_json::to_vec(rec)?;
            table.insert(key.as_str(), data.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_build(&self, project_id: &str, build_id: u64) -> Result<Option<BuildRecord>> {
        let key = Self::build_key(project_id, build_id);
        let txn = self.db.begin_read()?;
        let table = txn.open_table(BUILDS)?;
        match table.get(key.as_str())? {
            Some(data) => Ok(Some(serde_json::from_slice(data.value())?)),
            None => Ok(None),
        }
    }

    /// All build jobs for a project, newest build_id first.
    pub fn list_builds(&self, project_id: &str) -> Result<Vec<BuildRecord>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(BUILDS)?;
        let prefix = format!("{project_id}:");
        let mut builds = Vec::new();
        for entry in table.iter()? {
            let (key, value) = entry?;
            if key.value().starts_with(&prefix) {
                builds.push(serde_json::from_slice::<BuildRecord>(value.value())?);
            }
        }
        builds.sort_by_key(|b| std::cmp::Reverse(b.build_id));
        Ok(builds)
    }

    pub fn remove_build(&self, project_id: &str, build_id: u64) -> Result<bool> {
        let key = Self::build_key(project_id, build_id);
        let txn = self.db.begin_write()?;
        let existed = {
            let mut table = txn.open_table(BUILDS)?;
            table.remove(key.as_str())?.is_some()
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Keep only the `keep` most recent build records for a project (history
    /// bound; artifacts already live under the deployment, not the build job).
    pub fn prune_builds(&self, project_id: &str, keep: usize) -> Result<()> {
        let builds = self.list_builds(project_id)?;
        for old in builds.into_iter().skip(keep) {
            let _ = self.remove_build(project_id, old.build_id);
        }
        Ok(())
    }
}
