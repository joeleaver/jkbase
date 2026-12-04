//! The generic networked language-buildpack build harness.

use super::*;

/// Per-language build VM tuning (cargo wants more than `npm install`).
pub(crate) struct BuildTuning {
    pub(crate) vcpu: u32,
    pub(crate) guest_mem_mib: u32,
    pub(crate) cgroup_mem_mib: u64,
    pub(crate) cgroup_cpu_max: &'static str,
    pub(crate) scratch_mib: u64,
    pub(crate) output_mib: u64,
    pub(crate) timeout_secs: u64,
    pub(crate) fetch_deadline_secs: u64,
}

/// Generic NETWORKED pipeline build for the language buildpacks: tar `src`, run
/// it through the real `run_project_build` with the isolated build bridge + egress
/// proxy (so the buildpack must fetch deps through the proxy, fetch-then-seal),
/// and return the staged deployment. The source's `jkbase.toml` `language=` picks
/// `toolchain` via select_toolchain. Mirrors `bun_pipeline_build`'s networked arm.
pub(super) async fn networked_lang_build(
    project_id: &str,
    redb: &str,
    toolchain: &str,
    src: &Path,
    t: BuildTuning,
    build_id: u64,
) -> Option<BuildFixture> {
    networked_lang_build_try(project_id, redb, toolchain, src, t, build_id)
        .await
        .map(|r| r.expect("language server build should succeed"))
}

/// Like [`networked_lang_build`] but hands back the raw `run_project_build`
/// RESULT instead of unwrapping it — so a NEGATIVE test (e.g. a monorepo build
/// with the `context` widening OMITTED) can assert the build *fails*.
pub(crate) async fn networked_lang_build_try(
    project_id: &str,
    redb: &str,
    toolchain: &str,
    src: &Path,
    t: BuildTuning,
    build_id: u64,
) -> Option<Result<BuildFixture>> {
    networked_lang_build_opts(project_id, redb, toolchain, src, t, build_id, false).await
}

/// [`networked_lang_build_try`] with the `rebuild` flag exposed (per-target build reuse).
pub(crate) async fn networked_lang_build_opts(
    project_id: &str,
    redb: &str,
    toolchain: &str,
    src: &Path,
    t: BuildTuning,
    build_id: u64,
    rebuild: bool,
) -> Option<Result<BuildFixture>> {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return None;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return None;
    };
    let toolchain_dir = data.join("toolchains");
    if !toolchain_dir.join(toolchain).exists() {
        eprintln!("skip: {}/{toolchain} not baked", toolchain_dir.display());
        return None;
    }
    let kernel = fixture_kernel(&data);

    let mut tarbuf = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut tarbuf, flate2::Compression::fast());
        let mut tb = tar::Builder::new(enc);
        tb.append_dir_all(".", src).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }

    let store = Store::open(&data.join(redb)).unwrap();
    register_project(&store, project_id);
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

    // One registry per test process: the proxy is bound once and serves every build's pool,
    // so each pool must grant into the registry that proxy checks, as in production.
    static PEERS: std::sync::OnceLock<Arc<crate::egress_peers::PeerRegistry>> =
        std::sync::OnceLock::new();
    let peers = PEERS
        .get_or_init(crate::egress_peers::PeerRegistry::new)
        .clone();
    let pool = |peers| {
        Some(Arc::new(BuildNet::new(
            "jkbuild0".into(),
            "172.31.0.1".into(),
            3128,
            None,
            100_000,
            8,
            peers,
        )))
    };
    let net = match tokio::net::TcpListener::bind("172.31.0.1:3128").await {
        Ok(listener) => {
            tokio::spawn(crate::egress::serve(
                listener,
                Arc::new(
                    crate::egress::EgressConfig::with_default_allowlist().with_peers(peers.clone()),
                ),
            ));
            pool(peers)
        }
        // A multi-build test's earlier build already bound (and still serves) the proxy.
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => pool(peers),
        Err(e) => {
            eprintln!(
                "skip: cannot bind egress proxy 172.31.0.1:3128 ({e}); run `sudo tools/setup-build-net.sh`"
            );
            return None;
        }
    };

    let deps = Arc::new(BuildDeps {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: kernel.clone(),
        data_dir: data.clone(),
        deploy_dir: data.join("hosting"),
        toolchain_dir,
        store: store.clone(),
        chroot_base: data.join(format!("bj-{project_id}")),
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        parent_cgroup: "jkbase-build".into(),
        uid: 100_000,
        gid: 100_000,
        timeout: Duration::from_secs(t.timeout_secs),
        vcpu_count: t.vcpu,
        mem_size_mib: t.guest_mem_mib,
        cgroup_pids_max: 1024,
        cgroup_mem_max_bytes: t.cgroup_mem_mib * 1024 * 1024,
        cgroup_cpu_max: t.cgroup_cpu_max.into(),
        scratch_size_bytes: t.scratch_mib * 1024 * 1024,
        output_size_bytes: t.output_mib * 1024 * 1024,
        console_log_max_bytes: 1024 * 1024,
        max_concurrent: 1,
        mem_budget: Arc::new(crate::build_mem_budget::BuildMemBudget::unlimited()),
        disk_budget: Arc::new(crate::build_disk_budget::BuildDiskBudget::unlimited()),
        net: net.map_or(BuildNetwork::Offline, BuildNetwork::On),
        fetch_deadline: Duration::from_secs(t.fetch_deadline_secs),
        cache_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        cache_size_bytes: 1024 * 1024 * 1024,
        agent_bin: None,
    });
    std::fs::create_dir_all(&deps.chroot_base).unwrap();

    // A test job: held for the call, as the control API's deploy lock would be.

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();

    let staged = run_project_build(project_id.into(), build_id, tarbuf, BuildOptions { rebuild, no_cache: false }, deps.clone(), lock).await;
    Some(staged.map(|staged| BuildFixture {
        data,
        fc_release,
        kernel,
        store,
        staged,
    }))
}

/// Write the shared single-`api`-server jkbase.toml the boot helper expects
/// (it asserts a layered `api` server + routes `/`). `language` selects the
/// toolchain + the stamped runtime layer.
pub(crate) fn write_lang_manifest(src: &Path, name: &str, language: &str) {
    write(
        src.join("jkbase.toml"),
        &format!(
            "[project]\nname = \"{name}\"\n\n[servers.api]\nsource = \"./server\"\nlanguage = \"{language}\"\nport = 3000\n\n[routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n"
        ),
    );
}
