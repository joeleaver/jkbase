//! Unit tests, by the responsibility of the module they cover. Host-only: no build VM.

use super::test_prelude::*;

mod assemble;
mod collect;
mod disk_admission;
mod dockerfile;
mod lease;
mod manifest;
mod progress;
mod quota;
mod refusal;
mod release;
mod targets;
mod toolchain;
mod vm_id;

/// A unique scratch data dir for one test.
fn scratch_dir(prefix: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{nanos}"))
}

/// Host-only `BuildDeps` over `data` (no jailer, kernel or cgroup: nothing here boots a VM),
/// with the given build network and memory budget, and an unlimited disk budget.
fn host_only_deps(
    data: &Path,
    store: jkbase_control::store::Store,
    net: BuildNetwork,
    mem_budget: crate::build_mem_budget::BuildMemBudget,
) -> Arc<BuildDeps> {
    Arc::new(host_only_build_deps(data, store, net, mem_budget))
}

/// [`host_only_deps`], unshared, for a test to adjust before sharing it.
fn host_only_build_deps(
    data: &Path,
    store: jkbase_control::store::Store,
    net: BuildNetwork,
    mem_budget: crate::build_mem_budget::BuildMemBudget,
) -> BuildDeps {
    BuildDeps {
        jailer_bin: PathBuf::new(),
        firecracker_bin: PathBuf::new(),
        kernel_path: PathBuf::new(),
        data_dir: data.to_path_buf(),
        deploy_dir: data.join("hosting"),
        toolchain_dir: data.join("toolchains"),
        store,
        chroot_base: data.join("bj"),
        cgroup_mount: PathBuf::new(),
        parent_cgroup: String::new(),
        uid: 0,
        gid: 0,
        timeout: Duration::from_secs(1),
        vcpu_count: 1,
        mem_size_mib: 128,
        cgroup_pids_max: 1,
        cgroup_mem_max_bytes: 1,
        cgroup_cpu_max: String::new(),
        scratch_size_bytes: 0,
        output_size_bytes: 0,
        console_log_max_bytes: 0,
        max_concurrent: 1,
        mem_budget: Arc::new(mem_budget),
        disk_budget: Arc::new(crate::build_disk_budget::BuildDiskBudget::unlimited()),
        net,
        fetch_deadline: Duration::from_secs(1),
        cache_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        cache_size_bytes: 0,
        agent_bin: None,
    }
}

/// A gzipped tar of `src`, as a deploy uploads it.
fn tar_gz(src: &Path) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut buf, flate2::Compression::fast());
        let mut tb = tar::Builder::new(enc);
        tb.append_dir_all(".", src).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }
    buf
}

/// Save an empty `Building` record for `project_id`/`build_id`, as the control plane does.
fn save_building_record(store: &jkbase_control::store::Store, project_id: &str, build_id: u64) {
    use jkbase_control::store::{BuildPhase, BuildRecord};
    store
        .save_build(&BuildRecord {
            project_id: project_id.into(),
            build_id,
            phase: BuildPhase::Building,
            targets: vec![],
            log_tail: String::new(),
            phase_timings_ms: Default::default(),
            deployed_version: None,
            error: None,
            source_commit: None,
            build_timeout_secs: None,
            notes: Vec::new(),
            created_at: now(),
            updated_at: now(),
        })
        .unwrap();
}
