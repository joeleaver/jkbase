//! The harness the on-box Dockerfile tests share: a `builder = "dockerfile"` project built
//! through the real `run_project_build` on the isolated build net (3128 allowlist + 3129
//! public-any, as in production), and a reader for the layer cache it persists.
//!
//! Every test here needs KVM + root + `dockerfile.ext4` + outbound internet + the build bridge
//! (`sudo tools/dev net`), and skips (returning early, so it reports ok) without them.

use super::*;
use jkbase_orch::build_output;
use std::collections::{BTreeMap, BTreeSet};

/// How a harness build runs.
#[derive(Clone, Copy)]
pub(super) struct DfOptions {
    /// The host's default build-VM timeout (`BuildDeps::timeout`).
    pub(super) timeout: Duration,
    /// The network window (`BuildDeps::fetch_deadline`), host-wide.
    pub(super) fetch_deadline: Duration,
    /// The project's `build_timeout_secs` quota (admin-set), written before the build.
    pub(super) build_timeout_secs: Option<u32>,
    /// `jkbase deploy --rebuild`: build in a VM even when the target's inputs are unchanged.
    pub(super) rebuild: bool,
}

impl Default for DfOptions {
    fn default() -> Self {
        DfOptions {
            timeout: Duration::from_secs(600),
            fetch_deadline: Duration::from_secs(300),
            build_timeout_secs: None,
            rebuild: false,
        }
    }
}

/// One harness build: what `run_project_build` returned, and how long it took.
pub(super) struct DfBuild {
    pub(super) result: Result<BuildFixture>,
    pub(super) wall: Duration,
}

impl DfBuild {
    /// The fixture of a build that must have succeeded.
    pub(super) fn ok(self, what: &str) -> BuildFixture {
        self.result
            .unwrap_or_else(|e| panic!("{what}: the build should succeed: {e:#}"))
    }

    /// The error of a build that must have failed, as the tenant sees it.
    pub(super) fn err(self, what: &str) -> String {
        match self.result {
            Ok(fx) => panic!(
                "{what}: the build should fail (staged {})",
                fx.staged.display()
            ),
            Err(e) => format!("{e:#}"),
        }
    }
}

/// A python server (for a `python:*-alpine` image) answering every GET with 200 and `body`,
/// on `$PORT` (the platform's routing contract).
pub(super) fn py_server(body: &str) -> String {
    format!(
        "import os, http.server, socketserver\nBODY = b'{body}'\n\
         port = int(os.environ.get('PORT', '8080'))\n\
         class H(http.server.BaseHTTPRequestHandler):\n    def do_GET(self):\n        \
         self.send_response(200); self.send_header('Content-Length', str(len(BODY))); \
         self.end_headers(); self.wfile.write(BODY)\n    def log_message(self, *a):\n        \
         pass\nsocketserver.TCPServer(('0.0.0.0', port), H).serve_forever()\n"
    )
}

/// The remote source of [`remote_add_dockerfile`]: a small, long-lived public file.
pub(super) const REMOTE_ADD_URL: &str =
    "https://raw.githubusercontent.com/github/gitignore/main/Rust.gitignore";

/// A Dockerfile whose only content comes from a remote `ADD`, served by python on `$PORT`.
/// Its one stage is named `deps`, so the same file is a two-phase build with
/// `fetch_stage = "deps"`. (buildah writes a remote `ADD` 0600; the `RUN` makes it readable.)
pub(super) fn remote_add_dockerfile() -> String {
    format!(
        "FROM python:3.12-alpine AS deps\nADD {REMOTE_ADD_URL} /www/index.html\n\
         RUN chmod 0644 /www/index.html\n\
         CMD [\"sh\", \"-c\", \"exec python3 -m http.server \\\"$PORT\\\" --directory /www\"]\n"
    )
}

/// Write a single-server Dockerfile project into a fresh `src`: `jkbase.toml` (server `api` on
/// `port`, routed at `/`, with `fetch_stage` when given), the Dockerfile, and `files`.
pub(super) fn write_df_project(
    src: &Path,
    fetch_stage: Option<&str>,
    port: u16,
    dockerfile: &str,
    files: &[(&str, &str)],
) {
    let _ = std::fs::remove_dir_all(src);
    let stage = fetch_stage.map_or_else(String::new, |s| format!("fetch_stage = \"{s}\"\n"));
    write(
        src.join("jkbase.toml"),
        &format!(
            "[project]\nname = \"dffix\"\n[servers.api]\nbuilder = \"dockerfile\"\n\
             dockerfile = \"Dockerfile\"\n{stage}port = {port}\n\
             [routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n"
        ),
    );
    write(src.join("Dockerfile"), dockerfile);
    for (path, text) in files {
        write(src.join(path), text);
    }
}

/// Forget everything an earlier run of a test left for `project_id`: its store (and with it
/// the project's generation) and its build caches, so its first build is cold and boots a VM.
pub(super) fn fresh_project(data: &Path, project_id: &str, redb: &str) {
    let _ = std::fs::remove_file(data.join(redb));
    let _ = std::fs::remove_dir_all(data.join("buildcache").join(project_id));
}

/// The egress proxies a Dockerfile build reaches, bound once per test process (a multi-build
/// test's later builds reuse them), and a build-net pool granting into their peer registry.
/// `None` (with a skip note) if the build bridge isn't provisioned.
pub(super) async fn dockerfile_net() -> Option<Arc<BuildNet>> {
    static PEERS: std::sync::OnceLock<Arc<jkbase_egress::peers::PeerRegistry>> =
        std::sync::OnceLock::new();
    let peers = PEERS
        .get_or_init(jkbase_egress::peers::PeerRegistry::new)
        .clone();
    for (port, any) in [(3128, false), (3129, true)] {
        match tokio::net::TcpListener::bind(("172.31.0.1", port)).await {
            Ok(listener) => {
                let config = if any {
                    jkbase_egress::EgressConfig::allow_any_public()
                } else {
                    jkbase_egress::EgressConfig::with_default_allowlist()
                };
                tokio::spawn(jkbase_egress::serve(
                    listener,
                    Arc::new(config.with_peers(peers.clone())),
                ));
            }
            // An earlier build in this process bound (and still serves) it.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(e) => {
                eprintln!("skip: cannot bind 172.31.0.1:{port} ({e}); run `sudo tools/dev net`");
                return None;
            }
        }
    }
    Some(Arc::new(BuildNet::new(
        "jkbuild0".into(),
        "172.31.0.1".into(),
        3128,
        Some(3129),
        100_000,
        8,
        peers,
    )))
}

/// Build the Dockerfile project in `src` as `project_id`'s build `build_id`, through the real
/// `run_project_build` with the dockerfile toolchain and the build net. The store (`redb`) is
/// reopened per build and closed with the returned fixture, so a test can build again once it
/// has dropped it. `None` (with a skip note) when the box lacks what the build needs.
pub(super) async fn dockerfile_build(
    project_id: &str,
    redb: &str,
    src: &Path,
    build_id: u64,
    opts: DfOptions,
) -> Option<DfBuild> {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return None;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return None;
    };
    let toolchain_dir = data.join("toolchains");
    if !toolchain_dir.join("dockerfile.ext4").exists() {
        eprintln!(
            "skip: {}/dockerfile.ext4 not baked (run `tools/dev toolchains`)",
            toolchain_dir.display()
        );
        return None;
    }
    let kernel = fixture_kernel(&data);
    let net = dockerfile_net().await?;

    let mut tarbuf = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut tarbuf, flate2::Compression::fast());
        let mut tb = tar::Builder::new(enc);
        tb.append_dir_all(".", src).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }

    let store = Store::open(&data.join(redb)).unwrap();
    register_project(&store, project_id);
    if let Some(secs) = opts.build_timeout_secs {
        let quota = store.get_quota(project_id).unwrap();
        store
            .set_quota(
                project_id,
                &jkbase_control::store::QuotaLimits {
                    build_timeout_secs: Some(secs),
                    ..quota
                },
            )
            .unwrap();
    }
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
        timeout: opts.timeout,
        vcpu_count: 2,
        mem_size_mib: 2048, // buildah pull+flatten needs more than a thin bun build
        cgroup_pids_max: 1024,
        cgroup_mem_max_bytes: 2560 * 1024 * 1024,
        cgroup_cpu_max: "200000 100000".into(),
        // The orchestrator bumps these to the dockerfile floor (16 GiB / 6 GiB).
        scratch_size_bytes: 256 * 1024 * 1024,
        output_size_bytes: 64 * 1024 * 1024,
        console_log_max_bytes: 1024 * 1024,
        max_concurrent: 1,
        mem_budget: Arc::new(crate::build_mem_budget::BuildMemBudget::unlimited()),
        disk_budget: Arc::new(crate::build_disk_budget::BuildDiskBudget::unlimited()),
        net: BuildNetwork::On(net),
        fetch_deadline: opts.fetch_deadline,
        cache_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        cache_size_bytes: 512 * 1024 * 1024,
        agent_bin: None,
    });
    std::fs::create_dir_all(&deps.chroot_base).unwrap();

    // A test job: held for the call, as the control API's deploy lock would be.
    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();
    let options = BuildOptions {
        rebuild: opts.rebuild,
        no_cache: false,
    };
    let started = std::time::Instant::now();
    let staged = run_project_build(project_id.into(), build_id, tarbuf, options, deps, lock).await;
    let wall = started.elapsed();
    println!("--- {project_id} build {build_id}: {wall:?}");
    Some(DfBuild {
        result: staged.map(|staged| BuildFixture {
            data,
            fc_release,
            kernel,
            store,
            staged,
        }),
        wall,
    })
}

/// Whether build `build_id` of `project_id` reused the target's earlier artifact rather than
/// boot a build VM.
pub(super) fn target_reused(fx: &BuildFixture, project_id: &str, build_id: u64) -> bool {
    let record = fx
        .store
        .get_build(project_id, build_id)
        .unwrap()
        .expect("build record");
    assert_eq!(record.targets.len(), 1, "the fixture has one target");
    record.targets[0].cache_hit
}

/// The project's one persistent layer cache image (`buildcache/<id>/df-*.sealcap.img`).
pub(super) fn layer_cache_image(data: &Path, project_id: &str) -> PathBuf {
    let dir = data.join("buildcache").join(project_id);
    let images: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: no build cache dir ({e})", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("df-") && n.ends_with(".sealcap.img"))
        })
        .collect();
    assert_eq!(images.len(), 1, "one layer cache per target: {images:?}");
    images.into_iter().next().unwrap()
}

/// The images in a layer cache's container store, as `name → id`, read from buildah's own
/// `images.json` with debugfs (userspace, never mounted — the image is the test's to read).
pub(super) fn cached_images(image: &Path) -> BTreeMap<String, String> {
    let json = build_output::read_whole(
        image,
        "/containers/storage/overlay-images/images.json",
        64 << 20,
        jkbase_orch::host_io::IoClass::unplaced_build(),
    )
    .expect("read the layer cache with debugfs")
    .expect("the layer cache holds a container store");
    let entries: Vec<serde_json::Value> =
        serde_json::from_slice(&json).expect("images.json parses");
    let mut by_name = BTreeMap::new();
    for entry in entries {
        let id = entry["id"].as_str().expect("image id").to_string();
        for name in entry["names"].as_array().into_iter().flatten() {
            by_name.insert(name.as_str().unwrap().to_string(), id.clone());
        }
    }
    by_name
}

/// The step images each build kept (jkbuild tags every step image a build reports,
/// `localhost/jkbuild-keep:<seq>-<i>`, for GC), by build seq.
pub(super) fn kept_steps(images: &BTreeMap<String, String>) -> BTreeMap<u64, BTreeSet<String>> {
    let mut by_seq: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    for (name, id) in images {
        let Some(tag) = name.strip_prefix("localhost/jkbuild-keep:") else {
            continue;
        };
        let (seq, _) = tag.split_once('-').expect("keep tag is <seq>-<i>");
        by_seq
            .entry(seq.parse().expect("keep seq"))
            .or_default()
            .insert(id.clone());
    }
    by_seq
}

/// Assert the newest build in a layer cache rebuilt nothing: every step image it reported is
/// one the build before it made. A step that ran again would have committed a new image (its
/// history records when it ran), so a new id here is a step that missed the cache. Returns
/// how many step images the newest build reported.
pub(super) fn assert_newest_build_all_cache_hits(image: &Path, what: &str) -> usize {
    let steps = kept_steps(&cached_images(image));
    let seqs: Vec<&u64> = steps.keys().collect();
    assert_eq!(
        seqs.len(),
        2,
        "{what}: the cache keeps the two builds' step images: {steps:?}"
    );
    let (older, newer) = (&steps[seqs[0]], &steps[seqs[1]]);
    assert!(
        !newer.is_empty(),
        "{what}: the newest build reported no step images"
    );
    let rebuilt: Vec<&String> = newer.difference(older).collect();
    assert!(
        rebuilt.is_empty(),
        "{what}: the newest build made step images the earlier one hadn't, so it missed the \
         layer cache: {rebuilt:?} (earlier {older:?})"
    );
    newer.len()
}
