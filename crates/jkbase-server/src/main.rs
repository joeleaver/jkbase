mod adoption;
mod agent_client;
mod agent_watchdog;
mod auth_service;
mod bandwidth_cap;
mod boot;
mod boot_reconcile;
#[cfg(test)]
mod build_onbox;
mod build_reaper;
#[cfg(test)]
mod cache_shed_tests;
mod cdn_files;
mod cli;
mod data_disk;
mod db_admin;
mod db_backup_check;
mod db_backup_loop;
mod db_backup_prune;
mod db_gateway;
mod db_ops;
mod db_restore;
mod db_vm;
mod deploy;
mod deploy_gate;
mod deploy_slots;
mod disk_copier;
mod disk_health;
mod disk_io_priority;
mod disk_leave;
mod disk_moves;
mod disk_recovery;
mod disk_sleep;
mod disk_sweep;
mod disk_sweep_jail;
mod dns_forwarder;
mod earlier_moves;
mod files_limits;
mod flush_tries;
mod ha_lease;
mod ha_placement;
mod handoff;
mod hibernate;
mod idle;
mod jail_uids;
mod keep_warm;
mod l4_ports;
mod l4_runtime;
mod log_lines;
mod log_shipper;
mod mail_dns_cloudflare;
mod mail_edge;
mod mail_edge_stream;
mod mail_inbound_host;
#[cfg(test)]
mod mail_live_marketing;
#[cfg(test)]
mod mail_live_tests;
mod mail_ses;
mod mail_vm;
mod metering;
mod metering_loop;
mod orphan_allocs;
mod platform;
mod project_facts;
mod restore_disk;
mod rootfs_cas;
mod routes;
mod scheduler;
mod self_fence;
mod shutdown;
mod sleeps;
mod slot_release;
mod snapshot_single_use;
mod socket_activation;
mod tap;
mod teardown;
mod vm_end;
mod vm_identity;
mod vm_launch;
mod vm_lock;
mod vm_ops;
mod vm_retire;
mod vm_runtime;
#[cfg(test)]
mod vm_test_host;
mod vmm_fence;
mod wake;
mod wake_boot;
mod wake_commit;
mod wake_vm;

use crate::adoption::adopt_or_reap;
use crate::boot_reconcile::{
    backfill_domains, reconcile_baselayers_on_boot, reconcile_orphans_on_boot,
};
use crate::cli::{Args, resolve_guest_kernel, resolve_hostname, validate_substrate_selection};
use crate::data_disk::migrate_legacy_data_disks;
use crate::log_shipper::LogShipper;
use crate::metering_loop::SentByProxy;
use crate::orphan_allocs::cleanup_orphans;
use crate::platform::{Incarnations, PlatformState};
use crate::shutdown::{DRAIN_GRACE, shutdown_signal, upgrade_flag_path};
use crate::tap::{ensure_runtime_source_guard_chain, runtime_ebtables_lock};
use anyhow::{Context, Result};
use clap::Parser;
use jkbase_build::{self as build_orchestrator, build_disk_budget, build_mem_budget, build_sizing};
use jkbase_control::api;
use jkbase_control::logstore::LogStore;
use jkbase_control::store::{CDN_MARK_FILE, Store};
use jkbase_egress::{self as egress, build_ca, mirror, peers as egress_peers};
use jkbase_layer_plan as layer_plan;
use jkbase_offsite::{self as offsite, db_backup_store, db_retention};
use jkbase_proxy::storage::{StorageDownloads, StorageHost};
use jkbase_proxy::{self, ActivityTracker, DomainMap, new_domain_map, new_routing_table};
use jkbase_secret_file::{self as secret_file, key_pair as key_pair_file};
use jkbase_storage::{objectstore_service, slow_remote};
use jkbase_substrate::{DataDiskProvider, FlockLease, Lease};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::{Mutex, RwLock};
use tracing::info;

fn main() -> Result<()> {
    // The child that reads one tenant's file: before all else, with no thread and no secret.
    boot::static_copies::run_if_child();
    if jkbase_common::needs::answered_capabilities(jkbase_common::needs::SERVER_CAPABILITIES) {
        return Ok(());
    }
    // Single-threaded prologue (zero-bounce Phase 2): parse + scrub the systemd socket-activation
    // env (LISTEN_*) and arm FD_CLOEXEC on every inherited listener fd BEFORE the tokio runtime —
    // and thus any worker thread or fork+exec child (jailer/FC/buildpack) — exists. remove_var is
    // racy under threads (edition 2024) and an un-CLOEXEC'd :443 fd would leak into a tenant FC.
    socket_activation::init();
    // Same prologue, same reason: the secrets leave the environment before a child can inherit them.
    let env_secrets = secret_file::EnvSecrets::take(cli::SECRET_ENV)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(env_secrets))
}

async fn async_main(env_secrets: secret_file::EnvSecrets) -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to install rustls crypto provider");

    // Bootstrap subcommand: `jkbase-server gen-build-ca [<dir>]` materializes the
    // shared build-mirror CA (ca.key + ca.crt) and exits, so the toolchain bake can
    // inject the public cert before the server proper ever runs. Detected before
    // Args::parse() so it does not require the full run-time args (--fc-dir, etc.).
    if std::env::args().nth(1).as_deref() == Some("gen-build-ca") {
        return boot::gen_build_ca::run();
    }
    // `jkbase-server restore-files …`: a hand restore, with the server stopped.
    if std::env::args().nth(1).as_deref() == Some("restore-files") {
        std::process::exit(offsite::restore::cli::run().await);
    }

    // `jkbase-server restore-db …`: managed databases' backups, from their off-host copies.
    if std::env::args().nth(1).as_deref() == Some("restore-db") {
        std::process::exit(offsite::restore_db::cli::run().await);
    }

    // `jkbase-server restore-disk …`: apps' data disks, from their off-host copies.
    if std::env::args().nth(1).as_deref() == Some("restore-disk") {
        std::process::exit(restore_disk::run().await);
    }

    // `jkbase-server restore-control …`: the control store itself, onto a new machine.
    if std::env::args().nth(1).as_deref() == Some("restore-control") {
        std::process::exit(offsite::restore_control::cli::run().await);
    }

    // `jkbase-server write-needs …`: the list the check before each start reads, by hand.
    if std::env::args().nth(1).as_deref() == Some("write-needs") {
        return boot::needs::write_needs();
    }

    log_lines::init();
    tokio::spawn(log_lines::sign_of_life());

    let mut args = Args::parse();
    args.load_secrets(&env_secrets)?;
    drop(env_secrets);
    let args = args;

    // HA cluster identity (P0/P2) + [substrate] backend selection. The host id is the
    // configured --host-id, else the system hostname (single-node default); it names
    // this server in lease tokens and the P2 leader election. Validate the substrate
    // backend selection up front so a typo fails fast (the factory itself is not wired
    // until P1+).
    validate_substrate_selection(&args)?;
    let host_id = args
        .host_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(resolve_hostname);
    offsite::restore_control::hold::watch(&args.data_dir);
    info!(
        host_id = %host_id,
        region = %args.region,
        public_addr = ?args.public_addr,
        cap_vcpus = args.host_vcpus,
        cap_mem_mib = args.host_mem_mib,
        cap_max_vms = args.host_max_vms,
        control_store = %args.substrate_control_store,
        lease = %args.substrate_lease,
        data_disk = %args.substrate_data_disk,
        blob_store = %args.substrate_blob_store,
        "cluster config"
    );

    let data_dir = args.data_dir.clone();
    let guest_kernel = resolve_guest_kernel(&args.fc_dir);
    tracing::info!(kernel = %guest_kernel.display(), "guest kernel selected");

    tokio::fs::create_dir_all(&data_dir).await?;

    let db_path = data_dir.join("jkbase.redb");
    let deploy_dir = data_dir.join("hosting");
    tokio::fs::create_dir_all(&deploy_dir).await?;

    let store = Store::open(&db_path)?;
    boot::needs::enforce(&store, &data_dir)?;
    vmm_fence::start().await; // before anything below can start or adopt a VM
    store.cdn_use_mark(&data_dir.join(CDN_MARK_FILE), jkbase_control::auth::timestamp())?;
    // Off-host backups and the slow tier's provider copies, if configured: checked now so a bad
    // config stops the boot early.
    let slow_wiring = boot::slow_tier::Wiring::load(&args, &store)?;
    let logs_dir = data_dir.join("logs");
    tokio::fs::create_dir_all(&logs_dir).await?;
    let log_store = LogStore::new(logs_dir.clone());
    let log_shipper = LogShipper::new(log_store.clone(), logs_dir.join(".cursors.json"));

    // Zero-bounce Phase 2: cancellation tokens for the graceful data-plane drain on an upgrade
    // restart (cancelled in shutdown_signal's upgrade branch; bounded by the DRAIN_GRACE watchdog).
    let proxy_shutdown = tokio_util::sync::CancellationToken::new();
    let storage_shutdown = tokio_util::sync::CancellationToken::new();
    let auth_shutdown = tokio_util::sync::CancellationToken::new();
    // One write-gate set per process, shared by the object-store service and the control
    // plane's delete (P0-DEL-1).
    let project_gates = Arc::new(jkbase_control::project_gate::ProjectWriteGates::default());
    // One set of per-cache locks per process: the builds take them, and so does everything that
    // sheds a project's per-target build caches to make room for real data (design §2.3) —
    // activation, object writes refused for the storage quota, data-disk growth.
    let cache_locks: Arc<build_orchestrator::CacheLocks> = Arc::default();
    let layer_caches: Arc<dyn jkbase_control::api::LayerCaches> = Arc::new(
        build_orchestrator::ProjectLayerCaches::new(data_dir.clone(), cache_locks.clone()),
    );
    let (storage_join, objectstore_svc) = boot::services::spawn_storage(
        &args,
        data_dir.clone(),
        &store,
        project_gates.clone(),
        layer_caches.clone(),
        &slow_wiring,
        storage_shutdown.clone(),
    );
    let auth_join = boot::services::spawn_auth(&args, &store, auth_shutdown.clone());
    let routing_table = new_routing_table();
    // Which deployment each project serves (static edge, Part A): rebuilt from the store here,
    // then updated by the control plane at each commit point, and read by the proxy's static
    // edge. A store error leaves it empty: every project takes the VM path, as today.
    let served_deployments = jkbase_control::api::ServedDeployments::default();
    match jkbase_control::api::rebuild_served_deployments(&store, &served_deployments) {
        Ok(n) => info!(projects = n, "served-deployment table rebuilt"),
        Err(e) => tracing::error!(error = %e, "served-deployment table not rebuilt; left empty"),
    }
    let (static_edge, edge_switch) =
        boot::proxy::static_edge(&args, &deploy_dir, &served_deployments, &store).unzip();
    let domain_map: DomainMap = new_domain_map();
    let activity_tracker: ActivityTracker = Arc::new(RwLock::new(HashMap::new()));

    // Before anything can restore a VM: retire snapshots an older binary wrote in the legacy
    // in-place layout, which it kept while the guest restored from them ran — they can't be told
    // from stale ones (see `snapshot_single_use`). Before place_and_gc, so their rootfs blobs
    // aren't kept alive by records that will never restore.
    let retired = snapshot_single_use::drop_legacy_snapshot_records(&store)
        .context("retiring legacy-layout snapshot records")?;
    if retired > 0 {
        info!(
            retired,
            "retired legacy-layout snapshot records (those VMs cold-boot once)"
        );
    }

    // ORDER IS LOAD-BEARING: the base rootfs is CAS-ized and GC'd synchronously here, before any
    // loop that can boot/restore a VM is spawned and before the proxy binds (see place_and_gc).
    let (base_rootfs_path, base_rootfs_hash) =
        boot::base_rootfs::place_and_gc(&args, &data_dir, &store).await?;

    // Data-disk RWO substrate: R3 LocalLoop (loop-device exclusivity) + R2 FlockLease
    // (monotonic fence token). Migrate any legacy `{id}.ext4` disks to LocalLoop's
    // `{id}.img` naming so they become loop-managed + fenced. (`host_id` was resolved
    // from --host-id / the hostname at startup, above.)
    let data_disks_dir = data_dir.join("data-disks");
    migrate_legacy_data_disks(&data_disks_dir).await?;
    let data_disk: Arc<dyn DataDiskProvider> = Arc::new(data_disk::DisksByRole::open(&data_dir)?);
    let lease: Arc<dyn Lease> =
        Arc::new(FlockLease::open(data_dir.join("leases"), host_id.clone())?);

    let platform_egress = boot::egress_facts::platform_egress(&args);

    // HA P2: cluster leadership flag + the lease/host_id the cluster loops need
    // (the originals are moved into PlatformState below).
    let is_leader = Arc::new(AtomicBool::new(false));
    let lease_for_ha = lease.clone();
    let host_id_for_ha = host_id.clone();

    let vm_ends = jkbase_proxy::VmEnds::default();
    let platform = Arc::new(Mutex::new(PlatformState {
        vms: HashMap::new(),
        vm_states: HashMap::new(),
        vm_incarnations: Incarnations::default(),
        vm_rootfs_hashes: HashMap::new(),
        wake_failures: HashMap::new(),
        vm_locks: Default::default(),
        mail_steps: Default::default(),
        own_traffic: Default::default(),
        fc_stopping: HashMap::new(),
        closing: false,
        sleeps: Default::default(),
        flush_tries: Default::default(),
        deploying: Default::default(),
        vm_ends: vm_ends.clone(),
        store: store.clone(),
        firecracker_bin: args
            .fc_dir
            .join("release-v1.15.1-x86_64/firecracker-v1.15.1-x86_64"),
        earlier_launch: args.earlier_launch,
        earlier_since: earlier_moves::since(&store),
        kernel_path: guest_kernel.clone(),
        base_rootfs_path,
        base_rootfs_hash,
        data_dir: data_dir.clone(),
        data_disk,
        lease,
        disk_tokens: HashMap::new(),
        host_id,
        platform_egress,
        is_leader: is_leader.clone(),
        layer_caches: Some(layer_caches.clone()),
        served_deployments: served_deployments.clone(),
        disk_checks: disk_health::Shared::new(&data_dir, std::path::Path::new(disk_moves::MARKS)),
    }));

    boot::ha::spawn_cluster_loops(
        &platform,
        &routing_table,
        lease_for_ha,
        host_id_for_ha,
        is_leader,
        &store,
        &args,
    );

    let tls = boot::tls::setup(&args, &data_dir, &store, &domain_map).await?;
    let cert_manager = tls.cert_manager.clone();

    let store_for_builds = store.clone();
    let mut state = boot::control::app_state(
        &args,
        &store,
        &log_store,
        deploy_dir,
        &routing_table,
        &domain_map,
        &tls,
    )?;
    let planes = boot::Planes {
        platform: platform.clone(),
        routing: routing_table.clone(),
        domains: domain_map.clone(),
        shipper: log_shipper.clone(),
    };
    boot::control::wire_lifecycle_callbacks(&mut state, &planes);
    state.served_deployments = served_deployments.clone();
    state.static_edge = edge_switch;
    let mail_boot = boot::mail::prepare(&args)?;
    state.mail = mail_boot.settings.clone();
    let cdn = boot::cdn::prepare(&args, &store, cert_manager.as_ref())?;
    state.cdn = cdn.as_ref().map(|c| c.cdn.clone());
    state.project_gates = project_gates;
    state.objectstore = Some(objectstore_svc.clone());

    // Build pipeline. ORDER IS LOAD-BEARING: prepare_build_net reaps orphan build VMs BEFORE any
    // egress proxy binds or the memory budget admits a build, and binds the public-any listener
    // before the firewall scoping is armed.
    let (build_prep, public_any_proxy) =
        boot::builds::prepare_build_net(&args, &data_dir, &guest_kernel).await?;
    // The egress proxies serve only the peers this pool has leased (see egress_peers).
    let build_peers = build_prep.build_net.pool().map(|n| n.peers());
    // Pre-create + hook the runtime VM L2 source-guard chain at startup (defense in depth:
    // it exists before the first project wakes; per-TAP rules are added lazily in setup_tap).
    // Fail-closed — ebtables is a provisioned dependency (provision.sh / deploy-server.sh).
    {
        let _g = runtime_ebtables_lock().lock().await;
        ensure_runtime_source_guard_chain().await?;
    }
    let build_deps = boot::builds::prepare_build_deps(
        &args,
        &data_dir,
        store_for_builds,
        build_prep,
        cache_locks,
    )?;
    // Build-cache lineage sweep (boot + periodic): ages out idle projects' caches and any a
    // deleted project's interrupted purge left (design §6.2–6.3).
    build_orchestrator::spawn_cache_sweeper(build_deps.clone());
    // Activation drops a project's layer caches when a deploy fits its storage quota only
    // without them (design §6.4); it takes their per-cache locks, shared with the builds.
    state.layer_caches = Some(layer_caches);
    state.build_callback = Some(build_orchestrator::build_callback(build_deps));

    // The backup keys, and the slow tier's passes with them (none: they wait, and say so once).
    let slow_stop = tokio_util::sync::CancellationToken::new();
    let slow_passes = slow_wiring.install(
        &mut state,
        &objectstore_svc,
        Default::default(),
        slow_stop.clone(),
    );
    let (db_relay_registry, db_backup_ctx) = boot::db_wiring::wire_db_callbacks(
        &mut state,
        &planes,
        &data_dir,
        slow_wiring.into_offsite(),
    );

    let state = Arc::new(state);
    let router = api::router(state.clone(), args.domain.clone());

    let mut proxy_config = boot::proxy::proxy_config(
        &args,
        &store,
        &planes,
        &activity_tracker,
        cert_manager.clone(),
        &db_relay_registry,
        static_edge.clone(),
    )?;
    // The managed mailboxes' clients, on all their ports.
    let mail_clients = boot::mailbox_ports::Clients::default();
    proxy_config.mail_dav =
        boot::mailbox_ports::dav(&args, &planes, &store, cert_manager.as_ref(), &mail_clients);
    // Mail programs are told the servers' names only where those answer.
    proxy_config.mail_setup = proxy_config.mail_dav.is_some() && state.mailboxes;
    let mut files_address = boot::proxy::files_address(
        &args,
        &store,
        &objectstore_svc,
        &served_deployments,
        cert_manager.as_ref(),
    );
    if let Some(cdn) = &cdn {
        let (files, served) = (objectstore_svc.clone(), served_deployments.clone());
        files_address = Some(boot::cdn::join(cdn, files_address, files, served)?);
    }
    proxy_config.files = files_address.clone();
    let storage_downloads = StorageDownloads::new(served_deployments.clone());
    proxy_config.storage = Some(StorageHost {
        addr: format!("127.0.0.1:{}", args.storage_port),
        downloads: storage_downloads.clone(),
    });
    proxy_config.vm_ends = vm_ends;
    let proxy_port = proxy_config.http_port;
    let proxy_routes = routing_table.clone();

    // VM re-adoption §6b: BEFORE the proxy serves and BEFORE any wake-capable loop, verify every
    // Firecracker that survived the prior process, re-adopt the live ones (re-fence the
    // disk at a fresh epoch WITHOUT detaching, rebuild vms/vm_states/routing) and reap the rest.
    // Replaces the old blunt `pkill -9 firecracker` that would have SIGKILLed every survivor. Must
    // precede the reconcilers below so they see the adopted Running state (they are survivor-aware).
    // First of all, as a server killed during a disk copy leaves its VM paused or on the copy's device.
    // For any other VM that does nothing.
    disk_recovery::settle(&platform).await;
    adopt_or_reap(&platform, &routing_table, &domain_map).await;
    // P0-TAP: what the last server left idle. Each start asks again.
    if let Err(e) = tap::none_ownerless().await {
        tracing::error!(error = %format!("{e:#}"), "a slot's TAP has no owner; no VM is launched until it has gone");
    }
    tokio::spawn(disk_sweep::run(platform.clone()));
    // Every VM is known now, and what is left of copies is the sweep's.
    let offered = disk_copier::serve(db_backup_ctx.offsite.as_ref(), &platform).await;
    (state.disk_backups_offered).store(offered, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn(mail_vm::fence_loop::run(platform.clone()));
    // Adoption is complete — clear the upgrade flag so a later operator `stop`/`restart` without a
    // fresh flag drains/hibernates normally (and a crashed deploy's stale flag never lingers).
    let _ = std::fs::remove_file(upgrade_flag_path(&data_dir));

    // Reconcile state and build the domain map BEFORE the proxy serves traffic,
    // or apex/www/console would 404 in the gap.
    cleanup_orphans(&platform).await;
    reconcile_orphans_on_boot(&platform).await;
    reconcile_baselayers_on_boot(&platform).await;
    backfill_domains(&platform, &domain_map).await;
    // Only now is the domain map authoritative: stop serving cached certs for hosts
    // that are no longer Active domains (e.g. rows the boot purge just removed).
    if let Err(e) = jkbase_control::api::load_server_names(&state) {
        tracing::error!(error = %e, "mail server names not read: only the random ones work");
    }
    if let Some(ref cm) = cert_manager {
        cm.unload_unmapped_certs().await;
    }

    let proxy_tok = proxy_shutdown.clone();
    let proxy_join = tokio::spawn(async move {
        if let Err(e) = jkbase_proxy::serve(proxy_config, proxy_routes, proxy_tok).await {
            tracing::error!(error = %e, "proxy error");
        }
    });

    // The managed mailboxes' client ports, if on: with the proxy, once the platform is settled.
    let mailbox_ports = boot::mailbox_ports::start(
        &args,
        &planes,
        &store,
        &activity_tracker,
        cert_manager.as_ref(),
        mail_clients,
        &proxy_shutdown,
    );

    // Makes, changes and removes the mail VMs; nothing while no project has mailboxes.
    let mail_keeper = mail_vm::keeper::Keeper::new(&planes, mailbox_ports.sessions.clone(), &args);
    let _ = (state.disk_users).set(|image| Ok(jkbase_substrate::loops_using(image)?));
    let _ = (state.disk_on_hold).set(jkbase_mail_disk::restore_mark::in_between);
    let _ = state.mail_versions.set(mail_keeper.clone()); // set nowhere else
    let _ = state.mail_restores.set(mail_keeper.clone()); // set nowhere else
    tokio::spawn(mail_vm::keeper::run(mail_keeper));
    // And what is in them: the accounts follow the store's mailboxes.
    let mail_accounts =
        mail_vm::reconcile::Reconciler::new(&planes, store.clone(), mailbox_ports.sessions.clone());
    let _ = state.mail_access.set(mail_accounts.clone()); // set nowhere else
    let mail_deliveries =
        mail_vm::deliver::Deliverer::new(mail_accounts.clone(), activity_tracker.clone());
    tokio::spawn(mail_vm::reconcile::run(mail_accounts));
    // Reads a mailbox out into its project's bucket. First what the last server left of that.
    let mail_exports =
        mail_vm::export::Exporter::new(mail_deliveries.clone(), objectstore_svc.clone());
    mail_exports.end_old();
    let _ = state.mail_exports.set(mail_exports); // set nowhere else
    // Whether each of them takes mail at all.
    tokio::spawn(mail_vm::probe::run(mail_vm::probe::Prober::new(
        mail_deliveries.clone(),
    )));

    let (l4_registry, l4_plane) =
        boot::data_plane::spawn_data_plane(&store, &planes, &db_relay_registry).await;

    // Probe every Running VM's agent; record + restart one that stops answering (2026-12-11).
    agent_watchdog::spawn(planes.platform.clone(), state.clone());
    // Beside it, and not part of it: this one only looks and tells.
    disk_health::spawn(&planes.platform).await;

    // Managed mail: jkbase's own DNS records under `m.{domain}` and the delivery provider made to
    // match the control store, the send-ledger GC, and the mail edge's policy socket.
    let host_id = planes.platform.lock().await.host_id.clone();
    boot::mail::spawn(
        mail_boot,
        &state,
        &planes,
        &data_dir,
        cert_manager.clone(),
        &host_id,
        mail_deliveries,
    );

    if let (Some(cdn), Some(files)) = (&cdn, &files_address) {
        boot::cdn::spawn(cdn, files.clone(), store.clone(), args.cdn_poll_secs);
    }

    // Retry the cleanup of every project whose delete didn't finish (failed step or crash): the
    // id stays tombstoned — unregistrable — until it does. After the reconcilers + adoption above,
    // so the teardown sees the settled platform state.
    tokio::spawn(jkbase_control::api::server_names_loop(state.clone()));
    boot::loops::spawn_project_delete_retry_loop(state.clone());

    if let Some(edge) = &static_edge {
        boot::static_copies::start(edge, &data_dir, &store);
    }

    let earlier = boot::loops::spawn_loops(
        &args,
        &planes,
        &activity_tracker,
        &db_backup_ctx,
        boot::loops::Connections {
            db_relays: db_relay_registry.clone(),
            l4_plane: l4_plane.clone(),
            mail: mailbox_ports.sessions.clone(),
        },
        SentByProxy {
            static_edge,
            files_address,
            storage_downloads,
        },
    );
    let _ = state.earlier_vms.set(Arc::new(earlier)); // set nowhere else

    boot::egress_proxies::spawn_egress_proxies(&args, &data_dir, public_any_proxy, build_peers);

    // P0 (function-outbound-io, Phase 0): bind the control API to LOOPBACK, not 0.0.0.0.
    // The proxy reaches it at 127.0.0.1 (api_addr, above) and external clients reach it
    // via the `api.` reserved host THROUGH the proxy — nothing legitimate needs it on a
    // routable address. Binding 0.0.0.0 also put the socket on the runtime bridge IP
    // (172.16.0.1:9090), so a hostile guest's only barrier to the control plane was ufw
    // ordering; never listening off loopback closes that structurally (setup-bridge.sh's
    // JKRUNFW INPUT chain is the netfilter backstop). Threat model: all tenants untrusted.
    let addr = SocketAddr::from(([127, 0, 0, 1], args.api_port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(
        api = %addr,
        proxy = %format!("0.0.0.0:{proxy_port}"),
        "jkbase-server listening"
    );

    let platform_for_shutdown = platform.clone();
    let routing_for_shutdown = routing_table.clone();
    let shipper_for_shutdown = log_shipper.clone();
    // Set by shutdown_signal's upgrade branch so the post-serve code knows to exit(0) (never
    // unwind) rather than fall through to a normal return.
    let upgrade_kind = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Cancelled once the storage indexes are ready for the successor, or time is up for them.
    let indexes_ready = tokio_util::sync::CancellationToken::new();
    let serve_res = axum::serve(listener, router)
        .with_graceful_shutdown({
            let signal = shutdown_signal(
                platform_for_shutdown,
                routing_for_shutdown,
                shipper_for_shutdown,
                proxy_shutdown.clone(),
                storage_shutdown.clone(),
                auth_shutdown.clone(),
                upgrade_kind.clone(),
                indexes_ready.clone(),
                l4_registry.clone(),
            );
            let slow_stop = slow_stop.clone();
            async move {
                signal.await;
                slow_stop.cancel(); // both branches: no slow-tier pass outlives the serve
            }
        })
        .await;

    // UPGRADE path: NEVER let `main` unwind — a `?` here would drop PlatformState → vms →
    // VmInstance::Drop (kill_on_drop) SIGKILLing every Owned survivor (adversarial HIGH-2). The
    // api drained via axum's graceful shutdown (shutdown_signal RETURNED on the upgrade branch);
    // now finish the proxy + storage in-flight work under DRAIN_GRACE (the shutdown_signal watchdog
    // is the hard backstop if a join hangs), then exit(0) skipping all destructors.
    if upgrade_kind.load(std::sync::atomic::Ordering::SeqCst) {
        let _ = tokio::time::timeout(DRAIN_GRACE, async {
            let _ = proxy_join.await; // serve() returns once its in-flight connections drain
            let _ = mailbox_ports.serving.await; // likewise, its sessions cut within 4 s
            let _ = storage_join.await; // axum storage graceful drain returns
            let _ = auth_join.await; // axum jkbase-auth graceful drain returns
            boot::slow_tier::stopped(slow_passes).await; // a move in flight discards its rows
            indexes_ready.cancelled().await; // before DRAIN_GRACE from the SIGTERM ends
        })
        .await;
        // exit(0): survivors live in the jkbase-runtime cgroup, adopted by the successor; the open
        // socket DUPs close harmlessly (systemd keeps the originals listening for the successor).
        std::process::exit(0);
    }

    boot::slow_tier::stopped(slow_passes).await;
    serve_res?; // normal shutdown: shutdown_signal already hibernated the VMs
    Ok(())
}
