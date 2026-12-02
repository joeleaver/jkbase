mod app_start;
mod backend_proxy;
mod boot_config;
mod clock;
mod container_supervisor;
mod db_engine;
mod db_reach;
mod db_ready;
mod dmverity;
mod function_egress;
mod function_runtime;
mod guest_fs;
mod http_front;
mod l4_forward;
mod log_sink;
mod loopback_net;
mod objectstore_host;
mod routes;
mod sites;
mod static_server;

use anyhow::{Context, Result};
use app_start::{AppDb, HealthLoop, start_app_servers};
use container_supervisor::ContainerSupervisor;
use db_ready::{DbGate, DbStartGate};
use function_runtime::FunctionRuntime;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use jkbase_common::layers::RuntimeLayers;
use log_sink::LogSink;
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing::{error, info, warn};

use boot_config::{load_db_reach_facts, load_l4_facts, load_platform_egress, load_runtime_layers};
use db_reach::{DB_LEG_MAX_CONNS, RHYPEDB_HTTP_PORT, RHYPEDB_TCP_PORT, db_leg_loopback_proxy};
use guest_fs::{
    mount_content_drive, mount_data_disk, mount_filesystems, mount_layers, seed_entropy,
};
use http_front::handle_request;
use loopback_net::{L4_GUEST_LOOPBACK_MTU, add_loopback_flow_source, set_loopback_mtu};
use routes::{RouteEntry, load_route_config};
use sites::{SiteEntry, load_sites_config};

fn is_pid1() -> bool {
    std::process::id() == 1
}

struct AgentState {
    serve_dir: PathBuf,
    functions_dir: PathBuf,
    functions: FunctionRuntime,
    containers: Arc<ContainerSupervisor>,
    /// The one process-wide log sink (server output + function egress events),
    /// shared by every producer so the host shipper sees a single `(boot_id, seq)`
    /// cursor space. Read directly by the `/_jkbase/logs` endpoint.
    log_sink: Arc<LogSink>,
    route_config: Vec<RouteEntry>,
    sites: Vec<SiteEntry>,
    /// Host→agent managed-DB reach-plane splice secret ([R3]), read from the host-authored
    /// `_db_reach.json`. `Some` only for a project with a managed DB; the `/_jkbase/db`
    /// handler verifies it before splicing (a `None`/mismatch fails closed).
    db_splice_secret: Option<String>,
    /// The per-deploy rhypedb admin bearer ([RB1]), read from the same host-only
    /// `_db_reach.json`. Used ONLY to authorize the agent's own hard-coded loopback admin calls
    /// (`/admin/backup/stream` for a backup pull, `/admin/rewrite-covers` for the owner's
    /// rewrite pass) and the restore respawn — never served, never handed to a tenant process.
    db_admin_token: Option<String>,
    /// The cold-boot managed-DB start gate (apps held until the DB serves), reported in
    /// `/_jkbase/health` (proxied by the project status API, `GET /projects/{id}/status`) so a
    /// DB that never came up is visible there.
    db_gate: Arc<DbGate>,
}

#[tokio::main]
async fn main() -> Result<()> {
    // `jkbase-agent --precompile <in.wasm> <out.cwasm>`: AOT-compile a function with the
    // runtime's exact engine config so the agent deserializes it at boot instead of
    // recompiling the big JS engine. Invoked by the host deploy pipeline (it ships this
    // same binary), so the precompiler and loader configs can never drift.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--precompile") {
        let (Some(input), Some(output)) = (args.get(2), args.get(3)) else {
            eprintln!("usage: jkbase-agent --precompile <in.wasm> <out.cwasm>");
            std::process::exit(2);
        };
        function_runtime::precompile(Path::new(input), Path::new(output))?;
        return Ok(());
    }

    if is_pid1() {
        mount_filesystems();
        seed_entropy();
    }

    tracing_subscriber::fmt::init();

    // Discipline the guest wall clock against the host's KVM PTP device via chrony
    // (refclock PHC /dev/ptp0): it corrects the free-running-tsc frequency error and
    // any offset with no network. As PID 1 we own supervising chronyd. The
    // hibernate/resume jump is corrected instantly on demand via POST
    // /_jkbase/resync-clock (chronyc makestep), fired by the host after it resumes a
    // restored snapshot. See clock.rs.
    if is_pid1() {
        clock::start_chrony();
    }

    let serve_dir =
        PathBuf::from(std::env::var("JKBASE_SERVE_DIR").unwrap_or_else(|_| "/srv/www".to_string()));
    let functions_dir = PathBuf::from(
        std::env::var("JKBASE_FUNCTIONS_DIR")
            .unwrap_or_else(|_| serve_dir.join("_functions").to_string_lossy().to_string()),
    );
    let servers_dir = serve_dir.join("_servers");

    let mut layer_map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut db_lowerdirs: Option<Vec<PathBuf>> = None;
    if is_pid1() {
        mount_content_drive(serve_dir.to_str().unwrap_or("/srv/www"));
        // The metadata image carries _layers.json describing this boot's device
        // assignment: the data-disk device and each server's erofs overlay stack.
        match load_runtime_layers(&serve_dir) {
            Some(rl) => {
                // Layered image: mount the data disk only if the host mapped one
                // (the fixed /dev/vdc slot is now a layer, not a data disk), then
                // compose the erofs layer stack.
                if let Some(dev) = rl.data_device.as_deref() {
                    mount_data_disk(Some(dev));
                }
                // Fail-closed on a newer-than-known contract: an image whose schema
                // exceeds what this agent understands may carry integrity semantics
                // (e.g. a verity map) we cannot honour, so refuse the layered mounts
                // rather than silently mount them unverified. The data disk above is
                // schema-independent and still mounts.
                if rl.schema > RuntimeLayers::SCHEMA {
                    eprintln!(
                        "_layers.json schema {} is newer than this agent supports ({}); \
                         refusing layered mounts (fail-closed)",
                        rl.schema,
                        RuntimeLayers::SCHEMA
                    );
                } else {
                    let (lm, db) = mount_layers(&rl);
                    layer_map = lm;
                    db_lowerdirs = db;
                }
            }
            None => {
                // Legacy flat content image: data disk at the fixed /dev/vdc slot.
                mount_data_disk(None);
            }
        }
    }

    // The single shared log sink: one `seq` source + one `boot_id` for the whole
    // agent process, constructed here and handed to every log producer. Both the
    // server supervisor and (in the egress-observe path) the function runtime push
    // into it, so the host shipper dedups on one cursor space (P0-OBS-UNIFIED-SINK).
    let log_sink = Arc::new(LogSink::new());

    // Host-asserted platform egress facts (`_platform.json`): the OWN object-store host +
    // the platform's own public-IP deny-set. Read once at boot; the agent's egress gate
    // classifies against these. Absent/malformed ⇒ fail-closed defaults (no OWN host, empty
    // deny-set → rely on the netfilter fence for Zone 2; stricter, never wider).
    let platform_egress = load_platform_egress(&serve_dir);
    let egress_ctx = function_egress::EgressContext::new(&platform_egress, log_sink.clone())
        .context("build function egress context")?;

    let mut functions = FunctionRuntime::new(egress_ctx);
    if let Err(e) = functions.load_all_from_dir(&functions_dir) {
        error!(error = %e, "failed to load functions");
    }

    let func_names = functions.list_functions();
    if !func_names.is_empty() {
        info!(functions = ?func_names, "loaded WASM functions");
    }

    // Load the host-authored L4 facts (used again below to start the land-forward). If this project
    // serves any L4 UDP port, shrink the guest loopback MTU BEFORE the tenant server starts, so a
    // loopback-bound app (e.g. TS3) sizes its datagrams to the real transit + client path instead
    // of loopback's 64 KiB lie (see `L4_GUEST_LOOPBACK_MTU`). Best-effort — a failure only affects
    // oversized datagrams and never blocks startup.
    let l4 = load_l4_facts(&serve_dir);
    if !l4.ports.is_empty() {
        match set_loopback_mtu(L4_GUEST_LOOPBACK_MTU) {
            Ok(()) => info!(
                mtu = L4_GUEST_LOOPBACK_MTU,
                "l4: lowered guest loopback MTU so the app sizes datagrams to the real path"
            ),
            Err(e) => warn!(
                error = %e,
                "l4: failed to lower guest loopback MTU (large UDP replies may EMSGSIZE-drop)"
            ),
        }
    }
    // The address flows are presented to the app FROM (see `l4_forward::L4_FLOW_SOURCE_ADDR`).
    // Added before the land-forward starts so no flow ever binds before it exists, and only when
    // a land-forward WILL start (ports + a transit secret). On failure, fall back to `127.0.0.1` —
    // correct for every non-WebRTC app, and no worse than before.
    let l4_flow_source = if l4.ports.is_empty() || l4.transit_secret.is_empty() {
        Ipv4Addr::LOCALHOST
    } else {
        match add_loopback_flow_source(l4_forward::L4_FLOW_SOURCE_ADDR) {
            Ok(()) => {
                info!(
                    addr = %l4_forward::L4_FLOW_SOURCE_ADDR,
                    "l4: flows reach the app from a non-loopback source"
                );
                l4_forward::L4_FLOW_SOURCE_ADDR
            }
            Err(e) => {
                warn!(
                    error = %e,
                    "l4: failed to add the flow source address; flows will come from 127.0.0.1 \
                     (WebRTC clients that drop loopback mapped addresses, e.g. Firefox, will fail ICE)"
                );
                Ipv4Addr::LOCALHOST
            }
        }
    };

    let containers = Arc::new(ContainerSupervisor::new(
        servers_dir,
        layer_map,
        log_sink.clone(),
    ));
    // Managed database (RhypeDB): a dedicated, loopback-only supervised server composed
    // from the rhypedb runtime layer (overlay rhypedb:base) — NOT a tenant `_servers`
    // entry and never routed, reachable only at 127.0.0.1:4200 by the project's own app.
    // Schema (+ optional rules) are host-baked into `_database/` in the metadata image;
    // the agent seeds them into the DB's meta volume before the server starts.
    // Host-only reach-plane facts (splice secret + rhypedb admin token), loaded once from the
    // metadata image before the DB starts so the token can be injected into the DB's env.
    let db_reach = load_db_reach_facts(&serve_dir);
    let db_splice_secret =
        (!db_reach.splice_secret.is_empty()).then(|| db_reach.splice_secret.clone());
    let db_admin_token = (!db_reach.admin_token.is_empty()).then(|| db_reach.admin_token.clone());

    // P2 §7.6 — the app→DB in-guest leg. A dedicated project's app VM has NO co-located rhypedb
    // (`db_lowerdirs.is_none()`); its DB runs in a sibling DB VM. Start the in-guest loopback proxy
    // so tenant code reaches its DB on the SAME `127.0.0.1:4200/4201` as co-located — byte-for-byte
    // unchanged. Each accepted loopback connection is spliced to the host DB gateway on the bridge
    // gateway IP (`172.16.0.1`), which source-IP-authenticates and forwards to the DB VM's agent.
    // The `dedicated` flag is set ONLY on a dedicated APP image; a co-located app (which co-hosts
    // rhypedb on those ports) never sets it, so the two can't collide. Capture BEFORE the DB-start
    // block below moves `db_lowerdirs`.
    //
    // Corrupt-image guard ([R4]): a dedicated app image must NEVER also carry the rhypedb overlay —
    // that could only be a mis-built image, and silently co-locating a SECOND rhypedb (two DB
    // identities) is worse than failing closed. If we ever see `dedicated && db_lowerdirs.is_some()`,
    // shout and DROP the overlay so the co-located DB is not started and the leg (to the real
    // sibling DB VM) is used instead.
    if db_reach.dedicated && db_lowerdirs.is_some() {
        error!(
            "CORRUPT IMAGE: `_db_reach.json` marks this a dedicated app VM, but the metadata image \
             ALSO carries the rhypedb overlay — refusing to co-locate a second DB; using the app→DB \
             leg to the sibling DB VM instead"
        );
        db_lowerdirs = None;
    }
    let start_db_leg = db_reach.dedicated && db_lowerdirs.is_none();

    // What the apps' start gate (below) waits on: the co-located DB process, the dedicated
    // tier's loopback leg to the sibling DB VM, or nothing.
    let mut app_db = if start_db_leg {
        AppDb::Started
    } else {
        AppDb::NotConfigured
    };
    if let Some(lowerdirs) = db_lowerdirs {
        let schema_path = serve_dir.join("_database/schema.rhype");
        app_db = match std::fs::read(&schema_path) {
            Ok(schema) => {
                let rules = std::fs::read(serve_dir.join("_database/rules.rhype")).ok();
                // P4: the per-project PUBLIC JWKS rides the reserved channel (`_db_reach.json`),
                // host-authored like the admin token — never a tenant source file. Baked only when
                // the project opts into `[database].rules`; absent ⇒ rules-off.
                let jwks = db_reach.jwks.as_deref().map(str::as_bytes);
                match containers
                    .start_database(
                        db_admin_token.as_deref(),
                        &schema,
                        rules.as_deref(),
                        jwks,
                        lowerdirs,
                    )
                    .await
                {
                    Ok(()) => AppDb::Started,
                    Err(e) => AppDb::Failed(format!("{e:#}")),
                }
            }
            Err(e) => AppDb::Failed(format!(
                "schema missing from the metadata image ({}): {e}",
                schema_path.display()
            )),
        };
    }

    // P2 §7.6 — start the app→DB loopback proxy on a dedicated app VM (see `start_db_leg` above).
    if start_db_leg {
        info!(
            "dedicated tier: starting in-guest app→DB loopback proxy \
             (127.0.0.1:{RHYPEDB_HTTP_PORT}/{RHYPEDB_TCP_PORT} → host DB gateway {})",
            jkbase_common::config::DB_GATEWAY_IP
        );
        // HTTP plane (`POST /query`, …) and the native TCP wire (`@rhypedb/client`, subscriptions)
        // each get their own loopback listener → its matching host-gateway port; both share one
        // in-VM concurrency ceiling.
        let leg_permits = std::sync::Arc::new(tokio::sync::Semaphore::new(DB_LEG_MAX_CONNS));
        tokio::spawn(db_leg_loopback_proxy(
            RHYPEDB_HTTP_PORT,
            jkbase_common::config::DB_GATEWAY_HTTP_PORT,
            leg_permits.clone(),
        ));
        tokio::spawn(db_leg_loopback_proxy(
            RHYPEDB_TCP_PORT,
            jkbase_common::config::DB_GATEWAY_WIRE_PORT,
            leg_permits,
        ));
    }

    let route_config = load_route_config(&serve_dir);
    let sites = load_sites_config(&serve_dir);

    if !sites.is_empty() {
        for site in &sites {
            info!(
                site = %site.name,
                prefix = %site.prefix,
                root = %site.root.display(),
                spa = site.spa,
                "loaded site"
            );
        }
    }

    // Start-order guarantee: with a managed DB, the apps start only once it serves `/health`
    // (bounded wait; a miss is surfaced, never silently ignored — see `db_ready`). That wait
    // runs in the background so :80 binds now: the host waits on :80 before it boots a
    // dedicated project's DB VM. The supervisor's health loop starts with the first process
    // (the co-located DB now, else the apps).
    let health_loop = Arc::new(HealthLoop::new(containers.clone()));
    health_loop.ensure_running().await;
    let db_gate = Arc::new(DbGate::new(match app_db {
        AppDb::NotConfigured => DbStartGate::NotConfigured,
        AppDb::Started | AppDb::Failed(_) => DbStartGate::Waiting,
    }));
    let start_apps = start_app_servers(
        containers.clone(),
        health_loop,
        db_gate.clone(),
        log_sink.clone(),
        app_db.clone(),
    );
    if app_db == AppDb::NotConfigured {
        start_apps.await; // no DB: unchanged order — apps are up before :80 binds
    } else {
        tokio::spawn(start_apps);
    }

    // L4 (UDP) scale-to-zero ingress land-forward. The host relay dials `vm_ip:agent_udp_port` with
    // per-datagram-authenticated transit frames (`l4_transit`); each task const-time verifies +
    // strips the header and forwards the payload, from `l4_flow_source` (above), to
    // `127.0.0.1:guest_port` (the port the tenant's service binds in its OWN code — the agent never
    // binds eth0, P0-L4-1). Facts are host-authored and tenant-unforgeable (`_l4.json`). Empty
    // transit secret (old images / no `[l4.*]`) ⇒ start nothing (fail-closed — an empty key would
    // let a co-tenant forge the MAC). One task per port, each self-contained (not a field on
    // AgentState) so a fault on one port can't wedge another. `l4` was loaded above (for the
    // loopback-MTU decision); reuse it to start the land-forward.
    if !l4.transit_secret.is_empty() {
        for fact in &l4.ports {
            tokio::spawn(l4_forward::run_l4_land_forward(
                fact.clone(),
                l4.transit_secret.clone(),
                l4_flow_source,
            ));
        }
    }

    let port: u16 = std::env::var("JKBASE_PORT")
        .unwrap_or_else(|_| "80".to_string())
        .parse()?;

    let state = Arc::new(AgentState {
        serve_dir,
        functions_dir,
        functions,
        containers,
        log_sink,
        route_config,
        sites,
        db_splice_secret,
        db_admin_token,
        db_gate,
    });

    info!("jkbase-agent starting (pid {})", std::process::id());
    info!(port, "listening");

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = TcpListener::bind(addr).await?;

    loop {
        let (stream, _peer) = listener.accept().await?;
        // Which interface accepted this connection: the host reaches the agent over the
        // VM's eth0 (dest = guest_ip), the in-VM tenant app over loopback. Used to fence
        // `/_jkbase/*` control endpoints off guest loopback ([R3]). Unknown ⇒ not-loopback
        // (allow) so a local_addr glitch can't break host health checks — the /_jkbase/db
        // splice secret is the real gate regardless.
        let on_loopback = stream
            .local_addr()
            .map(|a| a.ip().is_loopback())
            .unwrap_or(false);
        let state = state.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req| handle_request(state.clone(), req, on_loopback));
            // with_upgrades(): required to proxy WebSockets through to the container.
            if let Err(e) = http1::Builder::new()
                .serve_connection(io, svc)
                .with_upgrades()
                .await
            {
                error!(error = %e, "connection error");
            }
        });
    }
}
