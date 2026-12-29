//! On-box validation of the *real* `run_project_build` fan-out (2 functions +
//! 1 server + a site) on live KVM. Ignored by default — needs root (jailer), a
//! baked toolchain, and the parent build cgroup provisioned. Build unprivileged
//! then run the test binary under sudo (mirrors the `build_vm_smoke` example):
//!
//!   cargo test -p jkbase-build --no-run
//!   sudo env JKB_DATA=/tmp/jkbob JKB_FC_RELEASE=/abs/.firecracker/release-v1.15.1-x86_64 \
//!       <test-bin> --ignored --nocapture full_fanout_builds_all_targets
//!
//! Expects `$JKB_DATA/vmlinux.bin` and `$JKB_DATA/toolchains/default.ext4`
//!
//! The on-box tests live in submodules by what they exercise; this module holds the fixture
//! types and runtime-boot helpers they share.

use super::test_prelude::*;
use jkbase_control::store::{BuildPhase, BuildRecord, Project, ProjectState, Store};

#[cfg(test)]
mod bun;
#[cfg(test)]
mod cache_lineage;
#[cfg(test)]
mod compile_cache;
#[cfg(test)]
mod console_flood;
#[cfg(test)]
mod df_harness;
#[cfg(test)]
mod df_layer_cache;
pub mod disk_check;
#[cfg(test)]
mod dockerfile;
#[cfg(test)]
mod fanout;
#[cfg(test)]
mod fetch_seal;
#[cfg(test)]
mod functions;
#[cfg(test)]
mod l4_tuple_pin;
#[cfg(test)]
mod l4_udp;
mod lang_harness;
#[cfg(test)]
mod languages;
#[cfg(test)]
mod late_listen;
#[cfg(test)]
mod managed_db;
#[cfg(test)]
mod managed_db_engine;
mod pipeline;
#[cfg(test)]
mod two_phase;
#[cfg(test)]
mod two_phase_seal;

pub use lang_harness::{BuildTuning, networked_lang_build_opts, write_lang_manifest};
use lang_harness::{networked_lang_build, networked_lang_build_try};
pub use pipeline::bun_pipeline_build;

const FN_BUILD: &str =
    "#!/bin/sh\nprintf '\\000asm\\001\\000\\000\\000' > \"$OUT/function.wasm\"\necho ok\n";

pub fn write(p: std::path::PathBuf, c: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, c).unwrap();
}

/// Register `project_id` in the harness store unless it already is, as `POST /projects` would
/// before any build: a build only attaches a warm cache for a project the store knows (it
/// reads the project's generation, P0-BC-1), so an unregistered fixture would always build cold.
pub fn register_project(store: &Store, project_id: &str) {
    if store.get_project(project_id).unwrap().is_none() {
        store
            .create_project(&Project {
                id: project_id.into(),
                name: project_id.into(),
                tenant_id: None,
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: vec![],
                generation: None,
            })
            .unwrap();
    }
}

/// Everything the on-box pipeline tests share after a successful build.
pub struct BuildFixture {
    pub data: PathBuf,
    pub fc_release: PathBuf,
    pub kernel: PathBuf,
    pub store: Store,
    pub staged: PathBuf,
}

/// Which fixture + network wiring `bun_pipeline_build` drives.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    /// No deps, no build script — the offline rung (no bridge/proxy/seal).
    OfflineNoDep,
    /// Like `OfflineNoDep`, but the app waits 5 s before binding its port: the cold-start
    /// readiness gate's fixture (the first request must wait for it, not get a 502).
    LateListen,
    /// Like `OfflineNoDep`, but the app talks to the co-located managed DB over
    /// loopback at runtime (no build network — the query is a runtime `fetch`).
    OfflineDatabase,
    /// Like `OfflineDatabase`, but the app FORWARDS the incoming request's
    /// `Authorization` header to the DB `/query` (P4 data-plane authz). Lets the test
    /// present / omit an end-user JWT per request and observe the rules engine's
    /// allow/deny — without baking any token into the image.
    AuthDatabase,
    /// Workspace monorepo with transitive deps + a dev dep to prune (fetch-then-seal).
    NetworkedMonorepo,
    /// A Solid/Vite app whose `bun run build` (`vite build`) only resolves
    /// solid-refresh's babel plugin when the toolchain ships real `node` — the
    /// regression guard for the bun-runtime resolver bug (`Cannot find module
    /// '../dist/babel.cjs'`). `bun run build` delegates vite's node-shebang bin to
    /// node when node is on PATH; without node it runs vite on bun's engine + fails.
    NetworkedSolidVite,
    /// A generic L4 UDP echo tenant: an HTTP server on :3000 (readiness) plus a loopback
    /// UDP echo on `127.0.0.1:9999` (the L4 service — bound in the app's own code, loopback
    /// ONLY, so the agent must `/proc/net/udp`-poll for readiness). Drives the whole L4 seam
    /// end-to-end: host edge socket → framed transit → agent land-forward → loopback echo →
    /// back. Offline (no deps, no build network).
    UdpEcho,
    UdpTuplePin,
    /// A tenant with long-lived connection endpoints: HTTP :3000 readiness, a `/ws`
    /// WebSocket echo, and a `/events` Server-Sent-Events tick stream. Drives the
    /// wake-on-WS activity re-stamp seam end-to-end (edge relay + ActivityBody through
    /// the real agent hop + a real microVM). Offline (no deps, no build network).
    WebSocket,
    /// A Bun app that speaks SMTP submission to the host gateway (`172.16.0.1:587`) for the test:
    /// `POST /smtp` with a JSON array of command lines plays them one reply at a time and answers
    /// the replies (M3). Offline (no deps, no build network).
    SmtpClient,
}

impl Workload {
    fn networked(self) -> bool {
        matches!(
            self,
            Workload::NetworkedMonorepo | Workload::NetworkedSolidVite
        )
    }
}

pub async fn sh(cmd: &str, args: &[&str]) -> std::io::Result<()> {
    let status = tokio::process::Command::new(cmd)
        .args(args)
        .status()
        .await?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "{cmd} {args:?} failed ({status})"
        )));
    }
    Ok(())
}

/// Poll a raw HTTP/1.0 GET until a 200, returning the trimmed body.
pub async fn poll_http_200(ip: &str, port: u16, timeout: Duration) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Ok(mut s) = tokio::net::TcpStream::connect((ip, port)).await {
            let _ = s.write_all(b"GET / HTTP/1.0\r\nHost: jkbase\r\n\r\n").await;
            let mut buf = Vec::new();
            if s.read_to_end(&mut buf).await.is_ok() {
                let text = String::from_utf8_lossy(&buf);
                if let Some((head, body)) = text.split_once("\r\n\r\n")
                    && head.lines().next().is_some_and(|l| l.contains(" 200 "))
                {
                    return Some(body.trim().to_string());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    None
}

/// The guest kernel these on-box fixtures boot.
///
/// `vmlinux.bin` — the symlink `adopt_kernel_symlink` maintains — WINS. It used to lose to a
/// hardcoded `vmlinux-6.12.92.bin`, copy-pasted into five call sites, which meant adopting a
/// different kernel silently had no effect on any of these tests while the old versioned file
/// was still on disk. That turned a kernel bisect into a null result and cost a contributor
/// real time (#85): the panic still named the old version, so the swap looked like it had been
/// applied. The versioned name stays only as a fallback for a box that has never adopted.
fn fixture_kernel(data: &Path) -> PathBuf {
    let adopted = data.join("vmlinux.bin");
    if adopted.exists() {
        return adopted;
    }
    data.join("vmlinux-6.12.92.bin")
}

/// Resolve the runtime-boot env (baselayers store + musl agent) shared by the
/// pipeline acceptance tests, or `None` (with a skip note) if unset.
pub fn resolve_runtime_env(fx: &BuildFixture) -> Option<(PathBuf, PathBuf)> {
    let store_dir = std::env::var("JKB_BASELAYERS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| fx.data.join("baselayers"));
    if !store_dir.join("platform.json").exists() {
        eprintln!("skip: no baselayers store at {}", store_dir.display());
        return None;
    }
    let agent_bin = match std::env::var("JKB_AGENT").map(PathBuf::from) {
        Ok(p) if p.exists() => p,
        Ok(p) => {
            eprintln!("skip: agent binary {} missing", p.display());
            return None;
        }
        Err(_) => {
            eprintln!("skip: set JKB_AGENT to the musl jkbase-agent binary");
            return None;
        }
    };
    Some((store_dir, agent_bin))
}

/// Boot the real `jkbase-agent` runtime VM for `fx`'s built deployment over a
/// point-to-point tap and return the body it serves at `/`. `tag` namespaces the
/// on-disk artifacts + tap; the caller picks a subnet clear of jkbuild0 (172.31.x).
#[allow(clippy::too_many_arguments)]
async fn boot_layered_and_curl(
    fx: &BuildFixture,
    store_dir: &Path,
    agent_bin: &Path,
    tag: &str,
    host_ip: &str,
    guest_ip: &str,
    guest_mac: &str,
) -> Option<String> {
    let ip = guest_ip.to_string();
    boot_layered_then(
        fx,
        store_dir,
        agent_bin,
        tag,
        host_ip,
        guest_ip,
        guest_mac,
        poll_http_200(&ip, 80, Duration::from_secs(45)),
    )
    .await
}

/// Boot the real `jkbase-agent` runtime VM for `fx`'s built deployment over a point-to-point tap,
/// run `probe` against it once it is started, then tear the VM and tap down and return what the
/// probe returned. `probe` is created by the caller (it captures the guest IP) and only starts
/// polling once awaited here, after the VM is up.
#[allow(clippy::too_many_arguments)]
async fn boot_layered_then<T>(
    fx: &BuildFixture,
    store_dir: &Path,
    agent_bin: &Path,
    tag: &str,
    host_ip: &str,
    guest_ip: &str,
    guest_mac: &str,
    probe: impl std::future::Future<Output = T>,
) -> T {
    use jkbase_orch::vm::{VmConfig, VmInstance};

    let images = layered_images(fx, store_dir, agent_bin, tag);
    // Point-to-point tap (clear of jkbuild0's 172.31.x).
    let tap = format!("jk{tag}");
    let _ = sh("ip", &["link", "del", &tap]).await;
    sh("ip", &["tuntap", "add", "dev", &tap, "mode", "tap"])
        .await
        .unwrap();
    sh(
        "ip",
        &["addr", "add", &format!("{host_ip}/24"), "dev", &tap],
    )
    .await
    .unwrap();
    sh("ip", &["link", "set", &tap, "up"]).await.unwrap();

    let config = VmConfig {
        firecracker_bin: fx.fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: fx.kernel.clone(),
        rootfs_path: images.rootfs,
        metadata_image_path: Some(images.metadata),
        layer_paths: images.layers,
        data_disk_path: None,
        vcpu_count: 2,
        mem_size_mib: 1024,
        tap_device: Some(tap.clone()),
        guest_mac: Some(guest_mac.to_string()),
        guest_ip: Some(guest_ip.to_string()),
        gateway_ip: Some(host_ip.to_string()),
        vsock_cid: None,
        runtime_cgroup_parent: None,
    };
    let runtime_dir = fx.data.join(format!("{tag}-run"));
    let mut vm = VmInstance::start(tag, &config, &runtime_dir)
        .await
        .expect("runtime VM should start");

    let res = probe.await;
    let _ = vm.stop().await;
    let _ = sh("ip", &["link", "del", &tap]).await;
    res
}

/// The three images a layered runtime VM boots from: its agent rootfs (vda), its metadata image
/// and its erofs layers.
pub struct LayeredImages {
    pub rootfs: PathBuf,
    pub metadata: PathBuf,
    pub layers: Vec<PathBuf>,
}

/// Resolve `fx`'s layer plan and bake the images a layered runtime VM for it boots from, treating
/// the staged build as the deployment dir. `tag` namespaces the files.
pub fn layered_images(
    fx: &BuildFixture,
    store_dir: &Path,
    agent_bin: &Path,
    tag: &str,
) -> LayeredImages {
    // Host glue under test: resolve the layer plan + bake the metadata image,
    // treating the staged build as the deployment dir.
    let plan = jkbase_layer_plan::compute_layer_plan(&fx.staged, store_dir, false, true)
        .expect("compute layer plan from the built deployment");
    assert!(
        !plan.layer_paths.is_empty(),
        "a layered server must resolve >=1 erofs layer"
    );
    assert!(
        plan.runtime_layers.servers.contains_key("api"),
        "_layers.json maps the api server"
    );

    let meta_img = fx.data.join(format!("{tag}-metadata.ext4"));
    jkbase_layer_plan::build_metadata_image(
        &fx.staged,
        &plan,
        &Default::default(),
        &Default::default(),
        None,
        None,
        None, /* l4_facts */
        &meta_img,
    )
    .expect("build the metadata image");

    // Agent base rootfs (vda). With JKB_ROOTFS set, boot the prebuilt apko rootfs
    // verbatim — it carries the agent as /sbin/init AND `veritysetup`, which the
    // dm-verity layers REQUIRE to activate in-guest (so the agent under test is the
    // one baked into that rootfs; JKB_AGENT is not injected in this mode). Otherwise
    // hand-roll a minimal static-agent rootfs with no userland — fine for plain
    // (non-verity) layers, but it cannot activate verity, so a verity'd store is refused
    // up front below (the agent would fail closed under it).
    let rootfs_img = if let Ok(prebuilt) = std::env::var("JKB_ROOTFS") {
        let p = PathBuf::from(prebuilt);
        assert!(p.exists(), "JKB_ROOTFS {} missing", p.display());
        p
    } else {
        // Without this check a verity'd store makes the agent (correctly) refuse the layers and
        // the test times out 45s later at "should serve HTTP 200", which reads like a broken
        // deploy rather than a missing test input.
        assert!(
            plan.runtime_layers.verity.is_empty(),
            "the layer store at {} is dm-verity'd ({} layer(s)), and the hand-rolled agent rootfs \
             has no `veritysetup`, so the agent would refuse to mount them: set JKB_ROOTFS to the \
             runtime rootfs (`tools/dev rootfs`; `tools/dev test` sets it for you)",
            store_dir.display(),
            plan.runtime_layers.verity.len()
        );
        let rootfs_stage = fx.data.join(format!("{tag}-vda-stage"));
        let _ = std::fs::remove_dir_all(&rootfs_stage);
        for d in ["sbin", "proc", "sys", "dev", "tmp", "srv/www", "mnt/data"] {
            std::fs::create_dir_all(rootfs_stage.join(d)).unwrap();
        }
        std::fs::copy(agent_bin, rootfs_stage.join("sbin/init")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let p = rootfs_stage.join("sbin/init");
            let mut perm = std::fs::metadata(&p).unwrap().permissions();
            perm.set_mode(0o755);
            std::fs::set_permissions(&p, perm).unwrap();
        }
        let rootfs_img = fx.data.join(format!("{tag}-vda.ext4"));
        jkbase_orch::build_image::build_ro_ext4_from_dir(
            &rootfs_stage,
            &rootfs_img,
            48,
            jkbase_orch::host_io::IoClass::unplaced_build(),
        )
        .unwrap();
        rootfs_img
    };
    LayeredImages {
        rootfs: rootfs_img,
        metadata: meta_img,
        layers: plan.layer_paths,
    }
}
