//! Ephemeral build microVM lifecycle.
//!
//! A build VM runs *untrusted, attacker-controlled* code (`build.rs`,
//! `setup.py`, npm hooks, CNB `bin/build`), so unlike a runtime VM
//! ([`crate::vm`]) it is launched under the Firecracker **jailer**
//! ([`crate::jailer`]): chroot, drop to a dedicated non-root uid/gid, cgroup-v2
//! resource limits, a fresh PID namespace, and the built-in advanced seccomp
//! filter. One VM per build, destroyed on completion or timeout.
//!
//! STILL REQUIRED before this may run real tenant builds (tracked on the
//! Overboard `jkbase` board, tag `build`):
//!   - **Box verification** — every `// VERIFY(build/jailer):` marker here and
//!     in [`crate::jailer`] must be confirmed on a real KVM host (no CI/KVM in
//!     this repo). The OOM-kill containment test is a ship-blocker.
//!   - **cgroup provisioning** — `<cgroup_mount>/<parent_cgroup>` must exist
//!     with `+pids +memory +cpu` in `cgroup.subtree_control`, provisioned to
//!     survive reboot. A missing `memory` controller means `memory.max` never
//!     applies and a hostile guest drives *host* OOM.
//!   - **Egress** — no NIC is attached; the egress proxy + fetch-then-seal land
//!     before any networked build.
//!   - **In-guest build-runner** — the guest agent that runs the build and
//!     powers off on completion is a separate card; this spine treats "guest
//!     powered off within the timeout" as completion.

mod cache;
mod config;
mod console;

pub use cache::sweep_cache_leftovers;
pub use config::{
    BuildOutcome, BuildRun, BuildVmConfig, BuildVmExit, CaptureRoom, ReturnedCache, SealCause,
    SealFn,
};
pub use console::{CACHE_SYNCED_MARKER, FETCH_COMPLETE_MARKER};

use cache::SealCapture;
use console::{BoundedLog, drain_into};

use crate::firecracker::{
    BootSource, Drive, FirecrackerClient, MachineConfig, NetworkInterface, VsockConfig,
};
use crate::jailer::{self, JailerConfig, JailerLayout};
use anyhow::{Context, Result, bail};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};

use tracing::{error, info, warn};

/// What a run records about its seal: how far the cache capture got (for teardown) and what
/// sealed the network (for the caller, [`BuildRun::seal`]).
struct SealRecord {
    capture: std::sync::Mutex<SealCapture>,
    cause: std::sync::OnceLock<SealCause>,
}

/// Host-side orchestrator for a single ephemeral, jailed build microVM.
pub struct BuildVm;

impl BuildVm {
    /// [`Self::run_returning_cache`] for a run WITHOUT a cache drive. One with a cache is
    /// refused: its image would come back with nobody to promote or discard it.
    pub async fn run(id: &str, config: &BuildVmConfig, runtime_dir: &Path) -> Result<BuildRun> {
        if config.cache_drive.is_some() {
            bail!("BuildVm::run takes no cache drive; use run_returning_cache");
        }
        Self::run_returning_cache(id, config, runtime_dir).await.result
    }

    /// Stage drives into a fresh jail, boot the VM under the jailer, wait for it
    /// to finish (or hit the wall-clock timeout), then tear everything down. The
    /// jail (and its `mknod`'d device nodes) is removed on every exit path.
    ///
    /// The cache image to keep (if any) comes back in [`BuildVmExit::cache`]; this never
    /// promotes it. Whether it may persist depends on things only the caller knows (the
    /// project still existing, its generation — design §6.2), so the caller decides.
    pub async fn run_returning_cache(
        id: &str,
        config: &BuildVmConfig,
        runtime_dir: &Path,
    ) -> BuildVmExit {
        let failed = |e| BuildVmExit {
            result: Err(e),
            cache: None,
        };
        let id = match jailer::sanitize_id(id) {
            Ok(id) => id,
            Err(e) => return failed(e),
        };
        // jailer names the chroot dir after the exec-file basename, not "firecracker".
        let Some(exec_basename) = config.firecracker_bin.file_name().and_then(|s| s.to_str())
        else {
            return failed(anyhow::anyhow!(
                "firecracker_bin has no valid UTF-8 file name"
            ));
        };
        let layout = JailerLayout::new(
            &config.chroot_base,
            &config.cgroup_mount,
            &config.parent_cgroup,
            exec_basename,
            &id,
        );

        let started = std::time::Instant::now();
        let record = SealRecord {
            capture: std::sync::Mutex::new(SealCapture::NotReached),
            cause: std::sync::OnceLock::new(),
        };
        let result = Self::run_inner(&id, config, runtime_dir, &layout, &record).await;
        let wall = started.elapsed();
        // Teardown runs whether the build succeeded, errored, or timed out — and
        // is the real containment guarantee (see [`Self::teardown`]). It also
        // reads the cgroup's total CPU before reaping it, for build metering.
        // A poisoned lock means a capture was in flight: fail closed.
        let seal = record.cause.get().copied();
        let capture = record.capture.into_inner().unwrap_or(SealCapture::Started);
        let (cpu_usec, cache) = Self::teardown(config, &layout, capture).await;
        BuildVmExit {
            result: result.map(|outcome| BuildRun {
                outcome,
                seal,
                cpu_usec,
                wall,
            }),
            cache,
        }
    }

    async fn run_inner(
        id: &str,
        config: &BuildVmConfig,
        runtime_dir: &Path,
        layout: &JailerLayout,
        record: &SealRecord,
    ) -> Result<BuildOutcome> {
        // Hard-linking RO images into the jail requires same-fs.
        jailer::assert_same_fs(&config.chroot_base, &config.toolchain_rootfs)?;
        jailer::assert_same_fs(&config.chroot_base, &config.source_drive)?;
        jailer::assert_same_fs(&config.chroot_base, &config.kernel_path)?;

        // CONFIRMED (2026-06-05, jailer docs + on-box): pre-staging drive files
        // into the chroot BEFORE launching jailer is the correct pattern. Jailer
        // "does nothing if the path exists" and never clobbers staged files;
        // firecracker-go-sdk likewise hard-links resources in pre-launch. We
        // reference them by chroot-relative path once the socket appears.
        //
        // Stale-state hygiene: a prior crashed/killed build may have skipped
        // teardown. Clear the socket and the whole per-id tree before staging.
        if layout.host_socket.exists() {
            let _ = std::fs::remove_file(&layout.host_socket);
        }
        if layout.chroot_id_dir.exists() {
            let _ = std::fs::remove_dir_all(&layout.chroot_id_dir);
        }
        std::fs::create_dir_all(&layout.drives_dir)
            .with_context(|| format!("create {}", layout.drives_dir.display()))?;
        // Pre-create run/ so the host socket connect doesn't race the jailer.
        // VERIFY(build/jailer): jailer tolerates a pre-existing run/.
        std::fs::create_dir_all(layout.chroot_root.join("run"))?;

        // RO: kernel + toolchain + source, hard-linked (must be 0o444 at source).
        jailer::stage_ro(&config.kernel_path, &layout.chroot_root.join("kernel"))?;
        jailer::stage_ro(
            &config.toolchain_rootfs,
            &layout.drives_dir.join("rootfs.img"),
        )?;
        jailer::stage_ro(&config.source_drive, &layout.drives_dir.join("source.img"))?;

        // RW: preallocated (non-sparse) so guest writes can't host-ENOSPC.
        jailer::stage_rw_prealloc(
            &layout.drives_dir.join("scratch.img"),
            config.scratch_size_bytes,
            config.uid,
            config.gid,
        )?;
        jailer::stage_rw_prealloc(
            &layout.drives_dir.join("output.img"),
            config.output_size_bytes,
            config.uid,
            config.gid,
        )?;
        if let Some(cache) = &config.cache_drive {
            jailer::assert_same_fs(&config.chroot_base, cache)?;
            // Move the persistent cache in (same-fs rename); moved back out in
            // teardown. VERIFY(build/jailer): cache image is preformatted/owned.
            std::fs::rename(cache, layout.drives_dir.join("cache.img"))
                .with_context(|| format!("move cache image {} into jail", cache.display()))?;
            jailer::chown_to(&layout.drives_dir.join("cache.img"), config.uid, config.gid)?;
        }

        // Bound the console log: a hostile guest can spam ttyS0 without limit, so
        // pipe firecracker's stdout/stderr and drain them into a byte-capped file
        // (config.console_log_max_bytes) rather than handing over an unbounded fd.
        // Past the ceiling, output is discarded with a one-time marker, so the
        // guest never blocks on a full pipe and never fills the host partition.
        let log_path = runtime_dir.join(format!("{id}.console.log"));
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let log_file =
            std::fs::File::create(&log_path).context("failed to create build VM console log")?;

        let jcfg = Self::jailer_config(id, config);
        info!(id, log = %log_path.display(), "spawning build microVM via jailer");
        let mut process = Command::new(&config.jailer_bin)
            .args(jcfg.argv(layout))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true) // panic backstop; teardown is the real guarantee
            .spawn()
            .context("failed to spawn jailer for build VM")?;

        let log = Arc::new(Mutex::new(BoundedLog::new(
            log_file,
            config.console_log_max_bytes,
        )));
        // Notified when a console drain spots the fetch-complete marker, so the
        // host can seal the network early (see [`configure_and_wait`]). `synced`
        // records the cache-synced marker that gates the seal-time cache capture.
        let seal_notify = Arc::new(Notify::new());
        let synced = Arc::new(AtomicBool::new(false));
        let mut drains = Vec::new();
        if let Some(out) = process.stdout.take() {
            drains.push(tokio::spawn(drain_into(
                out,
                log.clone(),
                seal_notify.clone(),
                synced.clone(),
            )));
        }
        if let Some(err) = process.stderr.take() {
            drains.push(tokio::spawn(drain_into(
                err,
                log.clone(),
                seal_notify.clone(),
                synced.clone(),
            )));
        }

        let outcome = Self::configure_and_wait(
            id,
            config,
            layout,
            &mut process,
            seal_notify,
            &synced,
            record,
        )
        .await;

        // Explicit reap of the jailer/firecracker child; the cgroup liveness
        // check in teardown is what actually guarantees no escapee survives.
        let _ = process.start_kill();
        let _ = process.wait().await;
        // Flush the console drains (the pipes close on exit → tasks finish).
        for d in drains {
            let _ = tokio::time::timeout(Duration::from_secs(2), d).await;
        }
        outcome
    }

    fn jailer_config(id: &str, config: &BuildVmConfig) -> JailerConfig {
        let cgroups = vec![
            ("pids.max".to_string(), config.cgroup_pids_max.to_string()),
            (
                "memory.max".to_string(),
                config.cgroup_mem_max_bytes.to_string(),
            ),
            // No swap: a hostile build can't push host into swap thrash.
            ("memory.swap.max".to_string(), "0".to_string()),
            ("cpu.max".to_string(), config.cgroup_cpu_max.clone()),
        ];
        let resource_limits = config
            .fsize_limit_bytes
            .map(|b| vec![("fsize".to_string(), b.to_string())])
            .unwrap_or_default();
        JailerConfig {
            jailer_bin: config.jailer_bin.clone(),
            firecracker_bin: config.firecracker_bin.clone(),
            id: id.to_string(),
            uid: config.uid,
            gid: config.gid,
            chroot_base: config.chroot_base.clone(),
            parent_cgroup: config.parent_cgroup.clone(),
            cgroups,
            resource_limits,
            netns: config.netns.clone(),
        }
    }

    async fn configure_and_wait(
        id: &str,
        config: &BuildVmConfig,
        layout: &JailerLayout,
        process: &mut Child,
        seal_notify: Arc<Notify>,
        synced: &AtomicBool,
        record: &SealRecord,
    ) -> Result<BuildOutcome> {
        wait_for_socket(&layout.host_socket, process).await?;
        // Host connects at the absolute socket path; firecracker's --api-sock
        // arg is the chroot-relative one — the two diverge under the jailer.
        let client = FirecrackerClient::new(&layout.host_socket);

        info!(id, "configuring build VM");
        client
            .set_machine_config(&MachineConfig {
                vcpu_count: config.vcpu_count,
                mem_size_mib: config.mem_size_mib,
            })
            .await?;
        let mut boot_args = "console=ttyS0 reboot=k panic=1 pci=off ro".to_string();
        if let (Some(ip), Some(gw)) = (&config.guest_ip, &config.gateway_ip) {
            // Kernel IP autoconfig for the FETCH phase; the host seals the network
            // (deletes the TAP) before the guest's COMPILE phase.
            boot_args.push_str(&format!(" ip={ip}::{gw}:255.255.255.0::eth0:off"));
        }
        if config.tap_device.is_some() {
            // No IPv6 in build VMs: the egress proxy is IPv4-only, and an IPv6
            // link-local address would otherwise bypass the IPv4 build firewall
            // (host services + other build VMs over fe80::).
            boot_args.push_str(" ipv6.disable=1");
        }
        if let Some(proxy) = &config.egress_proxy {
            boot_args.push_str(&format!(" jkbase.proxy={proxy}"));
        }
        if let Some(lang) = &config.lang_hint
            && !lang.is_empty()
            && lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            // Safe token only (it lands verbatim on the kernel cmdline).
            boot_args.push_str(&format!(" jkbase.lang={lang}"));
        }
        if config.export_layered {
            boot_args.push_str(" jkbase.export=layered");
        }
        if config.build_function {
            boot_args.push_str(" jkbase.kind=function");
        } else if config.build_static {
            boot_args.push_str(" jkbase.kind=static");
        }
        if let Some(builder) = &config.builder_hint
            && !builder.is_empty()
            && builder
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            boot_args.push_str(&format!(" jkbase.builder={builder}"));
        }
        if let Some(df) = &config.dockerfile
            && is_safe_cmdline_path(df)
        {
            // Path token (may contain '/' and '.'); validated to stay a single,
            // shell-meta-free kernel cmdline token.
            boot_args.push_str(&format!(" jkbase.dockerfile={df}"));
        }
        if let Some(sub) = &config.build_subdir
            && sub != "."
            && is_safe_cmdline_path(sub)
        {
            // The build subdir within the mounted context. `"."` (build at context
            // root) is the default and emits nothing — identical to a non-monorepo
            // build. Same single-token / no-traversal guarantee as `dockerfile`.
            boot_args.push_str(&format!(" jkbase.build_subdir={sub}"));
        }
        // The network window rides along only when the host will seal (a networked build).
        let window =
            (config.tap_device.is_some() && config.seal.is_some()).then_some(config.fetch_deadline);
        boot_args.push_str(&phase_args(config.fetch_stage.as_deref(), window)?);
        client
            .set_boot_source(&BootSource {
                kernel_image_path: "kernel".to_string(),
                boot_args,
            })
            .await?;

        // All paths are chroot-relative (inside drives/).
        client
            .set_drive(&Drive {
                drive_id: "rootfs".to_string(),
                path_on_host: layout.drive_rel("rootfs.img"),
                is_root_device: true,
                is_read_only: true,
            })
            .await?;
        client
            .set_drive(&Drive {
                drive_id: "scratch".to_string(),
                path_on_host: layout.drive_rel("scratch.img"),
                is_root_device: false,
                is_read_only: false,
            })
            .await?;
        client
            .set_drive(&Drive {
                drive_id: "source".to_string(),
                path_on_host: layout.drive_rel("source.img"),
                is_root_device: false,
                is_read_only: true,
            })
            .await?;
        client
            .set_drive(&Drive {
                drive_id: "output".to_string(),
                path_on_host: layout.drive_rel("output.img"),
                is_root_device: false,
                is_read_only: false,
            })
            .await?;
        if config.cache_drive.is_some() {
            client
                .set_drive(&Drive {
                    drive_id: "cache".to_string(),
                    path_on_host: layout.drive_rel("cache.img"),
                    is_root_device: false,
                    is_read_only: false,
                })
                .await?;
        }

        if let (Some(tap), Some(mac)) = (&config.tap_device, &config.guest_mac) {
            client
                .set_network_interface(&NetworkInterface {
                    iface_id: "eth0".to_string(),
                    guest_mac: mac.clone(),
                    host_dev_name: tap.clone(),
                })
                .await?;
        }

        if let Some(cid) = config.vsock_cid {
            client
                .set_vsock(&VsockConfig {
                    guest_cid: cid,
                    uds_path: layout.vsock_arg.to_string(),
                })
                .await?;
        }

        info!(
            id,
            timeout_secs = config.timeout.as_secs(),
            "booting build VM"
        );
        client.start().await?;

        // Fetch-then-seal: when a seal action is configured, the host tears the
        // network down once the guest signals fetch-complete (console marker) OR
        // at `fetch_deadline` — whichever first. The deadline is the hard cap, so
        // a hostile build gets the network for at most that long, even if it never
        // signals. Runs concurrently with the exit/timeout wait.
        let seal_fut = async {
            if config.seal.is_some() {
                tokio::select! {
                    _ = seal_notify.notified() => {
                        info!(id, "guest signalled fetch-complete; sealing network");
                        let _ = record.cause.set(SealCause::Signalled);
                    }
                    _ = tokio::time::sleep(config.fetch_deadline) => {
                        warn!(id, deadline_secs = config.fetch_deadline.as_secs(),
                              "fetch deadline reached; force-sealing network");
                        let _ = record.cause.set(SealCause::Deadline);
                    }
                }
                if let Some(seal) = &config.seal {
                    if config.persist_cache_from_seal && config.cache_drive.is_some() {
                        Self::seal_capturing_cache(
                            id,
                            config,
                            layout,
                            &client,
                            seal,
                            synced,
                            &record.capture,
                        )
                        .await?;
                    } else {
                        seal().await.context("seal the build network")?;
                    }
                    info!(id, "build network sealed (compile runs offline)");
                }
            } else {
                std::future::pending::<()>().await;
            }
            anyhow::Ok(())
        };
        tokio::pin!(seal_fut);
        let exit = process.wait();
        tokio::pin!(exit);
        let timeout = tokio::time::sleep(config.timeout);
        tokio::pin!(timeout);
        let mut sealed = config.seal.is_none();

        loop {
            tokio::select! {
                res = &mut seal_fut, if !sealed => {
                    sealed = true;
                    res?;
                }
                status = &mut exit => {
                    let status = status.context("failed waiting on build VM process")?;
                    return Ok(if status.success() {
                        info!(id, "build VM exited cleanly (guest powered off)");
                        BuildOutcome::Completed
                    } else {
                        let (code, signal) = (status.code(), status.signal());
                        warn!(id, ?code, ?signal, "build VM died abnormally (crash / cgroup OOM-kill)");
                        BuildOutcome::Crashed { code, signal }
                    });
                }
                _ = &mut timeout => {
                    warn!(
                        id,
                        timeout_secs = config.timeout.as_secs(),
                        "build VM exceeded wall-clock timeout; killing"
                    );
                    return Ok(BuildOutcome::TimedOut);
                }
            }
        }
    }


    /// Move artifacts out (raw bytes, never mounted), assert the cgroup is empty
    /// (force-killing any escapee), delete the jail, and alarm if anything —
    /// especially a `mknod`'d device node — survives. Best-effort but loud.
    async fn teardown(
        config: &BuildVmConfig,
        layout: &JailerLayout,
        capture: SealCapture,
    ) -> (Option<u64>, Option<ReturnedCache>) {
        // Move the output image out as RAW BYTES before deleting the jail. It is
        // attacker-controlled ext4, so the extractor MUST NOT mount it or run
        // any ext4 userspace tool (mount/losetup/blkid/file/e2fsck) — threat
        // model P0-3. A plain same-fs rename touches no filesystem parser.
        let in_jail_output = layout.drives_dir.join("output.img");
        if in_jail_output.exists() {
            if let Some(parent) = config.output_drive.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::rename(&in_jail_output, &config.output_drive) {
                warn!(error = %e, output = %config.output_drive.display(),
                      "failed to move build output image out of the jail");
            }
        }
        // Hand the cache to keep back to the caller, beside the persistent path — before
        // the jail (and a dropped live image with it) is deleted below.
        let returned = match &config.cache_drive {
            Some(cache) => Self::return_cache(config, layout, cache, &capture).await,
            None => None,
        };

        // Read the build cgroup's cumulative CPU (cpu.stat `usage_usec`) before it
        // is reaped below — observability only; billing is on `wall` (see `BuildRun`).
        let cpu_usec = read_cgroup_cpu_usec(&layout.cgroup_dir);

        // Liveness assertion: rmdir of the leaf cgroup only succeeds when it is
        // empty. If not, the PID-ns collapse didn't reap everything — kill the
        // whole cgroup (cgroup-v2 `cgroup.kill`) and retry. Do NOT trust the
        // pidns collapse alone.
        if std::fs::remove_dir(&layout.cgroup_dir).is_err() && layout.cgroup_dir.exists() {
            warn!(cgroup = %layout.cgroup_dir.display(),
                  "build VM cgroup not empty after reap; force-killing");
            let _ = std::fs::write(layout.cgroup_dir.join("cgroup.kill"), "1");
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = std::fs::remove_dir(&layout.cgroup_dir);
            if layout.cgroup_dir.exists() {
                error!(cgroup = %layout.cgroup_dir.display(),
                       "build VM cgroup STILL not reaped — possible escapee process");
            }
        }

        // Delete the jail: unlinks the RO hard links (shared inodes survive for
        // any concurrent jail), the preallocated RW images, and the mknod'd
        // device nodes (root unlinks; we never open() them).
        if let Err(e) = std::fs::remove_dir_all(&layout.chroot_id_dir) {
            warn!(error = %e, jail = %layout.chroot_id_dir.display(),
                  "failed to remove build VM jail");
        }

        // Device-node-leak alarm: a surviving `0o600 .../dev/kvm` is a standing
        // escape primitive, not a warning.
        if layout.chroot_id_dir.exists() {
            error!(jail = %layout.chroot_id_dir.display(),
                   "build VM jail NOT fully removed — possible leaked device node (escape primitive)");
        }

        (cpu_usec, returned)
    }
}

/// Read a cgroup-v2 leaf's cumulative CPU time (`cpu.stat` `usage_usec`, in
/// microseconds). `None` if the controller/file is absent or unparseable.
fn read_cgroup_cpu_usec(cgroup_dir: &Path) -> Option<u64> {
    let stat = std::fs::read_to_string(cgroup_dir.join("cpu.stat")).ok()?;
    for line in stat.lines() {
        if let Some(v) = line.strip_prefix("usage_usec ") {
            return v.trim().parse().ok();
        }
    }
    None
}

/// Poll for the Firecracker API socket, but only return once it exists AND the
/// jailer is still alive — so we never connect to a stale socket and never hang
/// waiting on a process that already died.
async fn wait_for_socket(socket_path: &Path, process: &mut Child) -> Result<()> {
    // ~10s: the jailer's chroot setup is slower than a bare firecracker spawn.
    for _ in 0..100 {
        if let Some(status) = process.try_wait()? {
            bail!(
                "jailer/firecracker exited ({status}) before the API socket appeared; see console log"
            );
        }
        if socket_path.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "Firecracker API socket did not appear at {}",
        socket_path.display()
    )
}


/// The two-phase Dockerfile cmdline tokens (design §4.1, §4.3): the fetch stage, and the
/// network window (`window`, when the host will seal) the guest bounds that stage by. An
/// invalid stage refuses the boot: dropping the token would silently build the whole
/// Dockerfile inside the window instead.
fn phase_args(fetch_stage: Option<&str>, window: Option<Duration>) -> Result<String> {
    use jkbuild_types::dockerfile::{
        FETCH_DEADLINE_CMDLINE_KEY, FETCH_STAGE_CMDLINE_KEY, is_valid_stage_name,
    };
    let mut args = String::new();
    if let Some(stage) = fetch_stage {
        if !is_valid_stage_name(stage) {
            bail!("fetch_stage {stage:?} is not a valid Dockerfile stage name");
        }
        args.push_str(&format!(" {FETCH_STAGE_CMDLINE_KEY}={stage}"));
    }
    if let Some(window) = window {
        args.push_str(&format!(
            " {FETCH_DEADLINE_CMDLINE_KEY}={}",
            window.as_secs()
        ));
    }
    Ok(args)
}

/// A path is safe to land verbatim on the kernel cmdline (as `jkbase.dockerfile=`
/// or `jkbase.build_subdir=`) iff it is a single token of path-y characters only:
/// alphanumerics plus `._-/`, non-empty, no leading `/` or `-`, and no `..`
/// traversal. Anything else (spaces, quotes, shell metacharacters) is rejected so it
/// cannot inject extra cmdline tokens. Shared so the orchestrator can reject such a
/// path at deploy time (`validate_manifest`) rather than silently dropping the token
/// here and building at the wrong dir — the two checks must use the same predicate.
pub fn is_safe_cmdline_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('-')
        && !p.contains("..")
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_cmdline_path_accepts_paths_rejects_injection() {
        assert!(is_safe_cmdline_path("Dockerfile"));
        assert!(is_safe_cmdline_path("docker/Dockerfile"));
        assert!(is_safe_cmdline_path("svc/api.Dockerfile"));
        assert!(!is_safe_cmdline_path("")); // empty
        assert!(!is_safe_cmdline_path("/etc/passwd")); // absolute
        assert!(!is_safe_cmdline_path("../escape/Dockerfile")); // traversal
        assert!(!is_safe_cmdline_path("a b/Dockerfile")); // space => extra token
        assert!(!is_safe_cmdline_path("Dockerfile;rm -rf")); // shell meta
        assert!(!is_safe_cmdline_path("-rf")); // leading dash => flag
    }

    #[test]
    fn phase_args_carry_the_stage_and_window_or_refuse_the_boot() {
        let window = Some(Duration::from_secs(600));
        assert_eq!(phase_args(None, None).unwrap(), "", "single-phase, offline");
        assert_eq!(
            phase_args(None, window).unwrap(),
            " jkbase.fetch_deadline=600"
        );
        assert_eq!(
            phase_args(Some("deps"), window).unwrap(),
            " jkbase.fetch_stage=deps jkbase.fetch_deadline=600"
        );
        for bad in ["", "Deps", "deps x", "deps jkbase.proxy=http://evil", "-x"] {
            assert!(phase_args(Some(bad), window).is_err(), "{bad:?}");
        }
    }
}
