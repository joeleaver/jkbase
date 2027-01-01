//! Build-pipeline provisioning: the build kernel, the orphan-build reaper, the isolated
//! build network (+ its public-any proxy listener) and the `BuildDeps` the callback runs on.

use crate::cli::Args;
use crate::{build_disk_budget, build_mem_budget, build_orchestrator, build_reaper, build_sizing};
use anyhow::{Context, Result};
use jkbase_control::store::Store;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// The public-any (:3129) egress proxy listener, bound before the firewall scoping is armed.
pub(crate) type PublicAnyProxy = (u16, String, tokio::net::TcpListener);

/// What the build-network phase hands on to `prepare_build_deps`.
pub(crate) struct BuildNetPrep {
    pub(crate) fc_release: PathBuf,
    pub(crate) build_kernel: PathBuf,
    pub(crate) build_uid: u32,
    pub(crate) build_net: build_orchestrator::BuildNetwork,
}

pub(crate) async fn prepare_build_net(
    args: &Args,
    data_dir: &Path,
    guest_kernel: &Path,
) -> Result<(BuildNetPrep, Option<PublicAnyProxy>)> {
    // Build-pipeline wiring: control owns the `POST /build` funnel + build-job;
    // this server owns jkbase-orch + the jailer privilege, exposed via
    // `build_callback` (mirrors `deploy_callback`). The kernel is staged onto the
    // data-dir filesystem (same-fs hard-link into the jail), and the parent build
    // cgroup is provisioned best-effort (needs root).
    let fc_release = args.fc_dir.join("release-v1.15.1-x86_64");
    let build_kernel = data_dir.join("build-kernel").join("vmlinux.bin");
    // Non-fatal: a build-provisioning gap disables builds but must not knock over
    // the (separate) runtime hosting path — the kernel here feeds only builds.
    if let Err(e) = build_orchestrator::stage_kernel(guest_kernel, &build_kernel) {
        tracing::warn!(error = %e, "build kernel staging failed; builds disabled until provisioned");
    }
    // Isolated build network (per-build TAP pool on the build bridge). Build VMs
    // reach only the egress proxy on the gateway; the firewall from
    // tools/setup-build-net.sh enforces it. `None` → offline builds.
    // Reap build VMs a previous process left running (an upgrade restart keeps VMs up for
    // zero-bounce, and nothing re-adopts a build): kill, un-TAP and un-jail them BEFORE any
    // egress proxy binds or the memory budget admits a build, so an orphan can neither reach
    // the new proxies nor hold memory the fresh budget doesn't count. Runtime VMs untouched.
    build_reaper::reap_orphan_builds(&build_reaper::ReapPaths::host(
        Path::new("/sys/fs/cgroup"),
        "jkbase-build",
        &data_dir.join("bj"),
    ))
    .await;
    let build_uid = crate::jail_uids::BUILD;
    // Bind the public-any (:3129) egress proxy listener BEFORE arming the firewall
    // scoping, so the per-VM :3129 grant is never opened toward a port nothing is
    // listening on (firewall posture stays consistent with the live service). OPT-IN:
    // only with --build-net + a distinct --build-proxy-any-port. Held to serve below.
    let public_any_proxy = if let Some(any_port) = args.build_proxy_any_port
        && args.build_net
        && any_port != args.build_proxy_port
    {
        let any_addr = format!("{}:{}", args.build_gateway, any_port);
        match tokio::net::TcpListener::bind(&any_addr).await {
            Ok(listener) => Some((any_port, any_addr, listener)),
            Err(e) => {
                tracing::error!(error = %e, addr = %any_addr,
                    "failed to bind public-any egress proxy — dockerfile builds get no broad egress");
                None
            }
        }
    } else {
        None
    };
    // Arm the per-VM scoping only for the port we actually bound.
    let effective_any_port = public_any_proxy.as_ref().map(|(p, _, _)| *p);
    let build_net = if args.build_net {
        Some(Arc::new(build_orchestrator::BuildNet::new(
            args.build_bridge.clone(),
            args.build_gateway.clone(),
            args.build_proxy_port,
            effective_any_port, // armed only if the :3129 listener actually bound
            build_uid,
            64, // concurrent build-network slots
            // Shared with the egress proxies (main hands `BuildNet::peers` to them).
            crate::egress_peers::PeerRegistry::new(),
        )))
    } else {
        None
    };
    // Fail closed: with --build-net we MUST NOT run attacker-controlled build VMs
    // unless their isolation firewall is actually provisioned + present. When the
    // public-any (:3129) proxy is active, also install the L2 source-guard that pins
    // each build VM to its own source IP/MAC — without it the per-lease :3129 grant
    // is spoofable (a hostile non-dockerfile VM could forge a dockerfile VM's IP).
    // Fail closed on socket destroy too: without it a released slot can carry its last
    // holder's queued proxy connection to the next (see `gate_on_socket_destroy`). That is a
    // missing kernel capability rather than a provisioning step, so it switches build
    // networking off — no pool, no proxies, every build VM refused — instead of keeping the
    // whole server (and its hosted projects) down.
    let (build_net, public_any_proxy) = match build_net {
        Some(net) => {
            net.verify_firewall().await?;
            net.ensure_source_guard().await?;
            let socket_destroy = net.probe_socket_destroy().await;
            gate_build_network(net, socket_destroy, public_any_proxy)
        }
        None => (build_orchestrator::BuildNetwork::Offline, public_any_proxy),
    };
    Ok((
        BuildNetPrep {
            fc_release,
            build_kernel,
            build_uid,
            build_net,
        },
        public_any_proxy,
    ))
}

/// The build network a verified pool runs as, gated on the boot socket-destroy probe
/// ([`build_orchestrator::gate_on_socket_destroy`]), and the public-any listener that goes with
/// it. A refusal logs the operator's full reason and drops the already-bound :3129 listener, so
/// nothing serves it; generic over the listener so the decision is testable without binding.
fn gate_build_network<L>(
    net: Arc<build_orchestrator::BuildNet>,
    socket_destroy: bool,
    public_any_proxy: Option<L>,
) -> (build_orchestrator::BuildNetwork, Option<L>) {
    let network = build_orchestrator::gate_on_socket_destroy(net, socket_destroy);
    match &network {
        build_orchestrator::BuildNetwork::Refused(reason) => {
            tracing::error!("{reason}");
            (network, None)
        }
        _ => (network, public_any_proxy),
    }
}

pub(crate) fn prepare_build_deps(
    args: &Args,
    data_dir: &Path,
    store_for_builds: Store,
    prep: BuildNetPrep,
    cache_locks: Arc<build_orchestrator::CacheLocks>,
) -> Result<Arc<build_orchestrator::BuildDeps>> {
    let BuildNetPrep {
        fc_release,
        build_kernel,
        build_uid,
        build_net,
    } = prep;
    // The default build VM (see the sizing note on `BuildDeps` below) and the host-wide budget
    // every build VM reserves from. A budget that can't fit even one default VM would fail
    // every build at runtime, so it is refused here instead.
    const BUILD_VM_MEM_MIB: u32 = 4096;
    const BUILD_VM_CGROUP_MEM_BYTES: u64 = 4608 * 1024 * 1024;
    const BUILD_VM_TIMEOUT: Duration =
        Duration::from_secs(jkbase_control::store::BUILD_TIMEOUT_SECS_DEFAULT as u64);
    let default_build_vm =
        build_sizing::size_for(BUILD_VM_MEM_MIB, BUILD_VM_CGROUP_MEM_BYTES, None);
    if args.build_mem_budget_mib < default_build_vm.reserve_mib() {
        anyhow::bail!(
            "--build-mem-budget-mib {} is smaller than one default build VM ({} MiB)",
            args.build_mem_budget_mib,
            default_build_vm.reserve_mib()
        );
    }
    // Bounded by the longest build any project may be granted, not the default (see there).
    let build_mem_budget = Arc::new(build_mem_budget::BuildMemBudget::new(
        args.build_mem_budget_mib,
        build_sizing::budget_max_wait(),
    ));
    info!(
        budget_mib = build_mem_budget.total_mib(),
        "build-memory budget"
    );
    // The build-disk budget is re-sampled at every admission, so nothing is refused here: a
    // full disk at boot only means builds wait or are refused until space frees.
    let floor_bytes = args
        .build_disk_floor_gib
        .checked_mul(1 << 30)
        .context("--build-disk-floor-gib overflows")?;
    let build_disk_budget = Arc::new(build_disk_budget::BuildDiskBudget::new(
        Arc::new(build_disk_budget::HostDiskProbe {
            data_dir: data_dir.to_path_buf(),
            floor_bytes,
        }),
        build_sizing::budget_max_wait(),
    ));
    match build_disk_budget.sample() {
        Ok(s) => info!(
            free = %build_disk_budget::gib(s.free_bytes),
            reserve = %build_disk_budget::gib(s.reserve_bytes),
            capacity = %build_disk_budget::gib(s.capacity()),
            "build-disk budget"
        ),
        Err(e) => warn!(
            error = %e,
            data_dir = %data_dir.display(),
            "build-disk budget: cannot sample the data-dir filesystem; builds are refused until it can"
        ),
    }
    let build_deps = Arc::new(build_orchestrator::BuildDeps {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: build_kernel,
        data_dir: data_dir.to_path_buf(),
        deploy_dir: data_dir.join("hosting"),
        toolchain_dir: data_dir.join("toolchains"),
        store: store_for_builds,
        // Prefixes every jailer chroot. Its depth is not bounded by sun_path: the host
        // reaches the API socket through `jkbase_orch::uds::UdsAddr`.
        chroot_base: data_dir.join("bj"),
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        parent_cgroup: "jkbase-build".to_string(),
        uid: build_uid,
        gid: build_uid,
        // Sized for real apps (Vite/monorepo builds + sizeable node_modules), not the
        // toy fixtures: a Vite build can use multiple GiB of RAM, the full (dev-incl.)
        // install + source + build output needs GiB of scratch, and the app erofs blob
        // needs room in the output drive even after the production prune. The cgroup
        // memory cap (> guest RAM) keeps a hostile build from host-OOM. Tunable per box.
        // DEFAULT timeout + vCPUs; a project's admin-set `build_timeout_secs` / `build_vcpus`
        // replace them (`build_sizing`). `fetch_deadline` below is host-wide, never per project.
        timeout: BUILD_VM_TIMEOUT,
        vcpu_count: 4,
        mem_size_mib: BUILD_VM_MEM_MIB,
        cgroup_pids_max: 1024,
        cgroup_mem_max_bytes: BUILD_VM_CGROUP_MEM_BYTES,
        cgroup_cpu_max: "400000 100000".to_string(),
        scratch_size_bytes: 4096 * 1024 * 1024,
        output_size_bytes: 1024 * 1024 * 1024,
        console_log_max_bytes: 1024 * 1024,
        max_concurrent: 4,
        mem_budget: build_mem_budget.clone(),
        disk_budget: build_disk_budget,
        net: build_net,
        fetch_deadline: Duration::from_secs(600),
        cache_locks,
        // Per-(project,language) warm cache image (vde): sparse 4 GiB logical, grows
        // on demand, billed by actual blocks against the project storage quota.
        cache_size_bytes: 4096 * 1024 * 1024,
        // The agent binary doubles as the function precompiler (host-side `--precompile`),
        // so a function's component compiles once at deploy, not on every cold VM boot.
        agent_bin: Some(args.agent_bin.clone()),
    });
    // The jail chroot base + toolchain dir must exist on the data-dir fs.
    let _ = std::fs::create_dir_all(&build_deps.chroot_base);
    let _ = std::fs::create_dir_all(&build_deps.toolchain_dir);
    build_orchestrator::provision_cgroup(&build_deps.cgroup_mount, &build_deps.parent_cgroup);
    // Builds (their VMs and the host's own mkfs/cp/debugfs for them) and ops jobs yield the
    // disk to tenants: an io.max cap, then route build subprocesses into the build cgroup.
    // After the cgroup exists, before any build can be admitted.
    crate::disk_io_priority::provision_host(
        &build_deps.data_dir,
        &build_deps.cgroup_mount,
        &build_deps.parent_cgroup,
        crate::disk_io_priority::Caps {
            mibps: args.build_io_max_mibps,
            iops: args.build_io_max_iops,
        },
    );
    // Fail builds left mid-flight by a previous crash + reap their orphan dirs.
    build_orchestrator::reconcile_on_boot(
        &build_deps.store,
        &build_deps.data_dir,
        &build_deps.deploy_dir,
    );
    Ok(build_deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use build_orchestrator::{BuildNet, BuildNetwork};

    fn pool() -> Arc<BuildNet> {
        Arc::new(BuildNet::new(
            "jkbuild0".into(),
            "172.31.0.1".into(),
            3128,
            Some(3129),
            100_000,
            4,
            crate::egress_peers::PeerRegistry::new(),
        ))
    }

    /// A failed socket-destroy probe must not leave the pool running (`On`) nor keep the bound
    /// public-any listener; a passing one keeps both.
    #[test]
    fn failed_probe_refuses_the_pool_and_drops_the_public_any_listener() {
        let (network, any) = gate_build_network(pool(), false, Some("listener"));
        assert!(
            matches!(network, BuildNetwork::Refused(_)),
            "a failed probe refuses"
        );
        assert!(
            network.pool().is_none(),
            "no pool, so no leases and no gated proxies"
        );
        assert!(
            any.is_none(),
            "the bound :3129 listener is dropped, not served"
        );

        let net = pool();
        let (network, any) = gate_build_network(Arc::clone(&net), true, Some("listener"));
        match network {
            BuildNetwork::On(on) => assert!(Arc::ptr_eq(&on, &net)),
            _ => panic!("a passing probe keeps the build network"),
        }
        assert_eq!(any, Some("listener"));
    }
}
