pub mod accept;
pub mod db_ingress;
pub mod db_preamble;
pub mod db_relay;
pub mod edge;
pub mod files;
pub mod l4_egress;
pub mod l4_ingress;
pub mod l4_plane;
pub mod mail_dav;
pub mod mail_ports;
pub mod tls;

mod body;
mod control_path;
mod forward;
mod headers;
mod host;
mod listen;
mod mail_setup;
#[cfg(test)]
mod tests;

use body::{ProxyBody, full_body};
use forward::{
    bad_gateway, forward_request, forward_to_api, not_found, not_found_plain, payment_required,
};
pub use headers::ClientInfo;
use host::{extract_subdomain, is_platform_host, request_hostname, resolve_domain};
use listen::{serve_http, serve_http_redirect, serve_https};

use anyhow::Result;
use hyper::{Request, Response, StatusCode};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

/// Running backends: host-key → VM IP (fast path; only entries for live VMs).
pub type RoutingTable = Arc<RwLock<HashMap<String, String>>>;
pub type ActivityTracker = Arc<RwLock<HashMap<String, Instant>>>;
/// Why a wake didn't return a routable backend.
#[derive(Debug)]
pub enum WakeError {
    /// Project is over an enforced quota; do not retry until the period resets.
    /// Surfaced as HTTP 402 with no Retry-After.
    OverQuota(String),
    /// Transient (still starting up / restore in progress). Surfaced as 503.
    Unavailable(String),
    /// Registered, but it has no deployable content (artifacts gone) — it can never
    /// wake until the owner redeploys. Surfaced as 503 with a clear message and NO
    /// retry encouragement, so the proxy doesn't loop forever on "starting up".
    Gone(String),
    /// Throttled — the per-project `WAKE_BACKOFF` or the L4 plane's rate/budget cap refused
    /// this wake (distinct from a transient failure). Surfaced like [`WakeError::Unavailable`]
    /// at the HTTP/DB edge (503 + `Retry-After`); the L4 UDP responder drops silently.
    RateLimited(String),
}

pub type WakeCallback = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<String, WakeError>> + Send>> + Send + Sync,
>;

/// The VM serving a project's managed DB, awake, and the host→agent splice secret ([R3]) it
/// answers to. One value, because a wake can be a deploy (a project without an allocation), which
/// rotates the secret: one read before the wake is refused with a 404.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbReach {
    pub vm_ip: String,
    pub splice_secret: String,
}

/// [`WakeCallback`] for the VM serving a project's managed DB.
pub type DbWakeCallback = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<DbReach, WakeError>> + Send>>
        + Send
        + Sync,
>;

/// A successful managed-DB reach-plane authentication: the AUTHORITATIVE project (from
/// the key, not SNI — [R1]). The splice secret comes with the wake ([`DbReach`]).
pub struct DbAuthOk {
    pub project_id: String,
    /// The project's owning tenant (`None` for an ownerless project) — the dimension
    /// the per-tenant warm-VM quota is enforced on. Resolved server-side.
    pub tenant_id: Option<String>,
    /// The owner's effective per-tenant warm-VM cap (from the tenant-quota override
    /// or the platform default), resolved server-side at auth so the edge enforces it
    /// without a control-store dependency. Ignored when `tenant_id` is `None`.
    pub warm_vm_max: u32,
    /// The owner's effective per-tenant relay-COUNT cap (total live relays across all
    /// its projects), resolved server-side alongside `warm_vm_max`. Bounds the tenant's
    /// slice of the global relay pool. Ignored when `tenant_id` is `None`.
    pub warm_relay_max: u32,
}

/// Authenticate a DB reach preamble: `(akid, secret, claimed_project_from_sni)` →
/// `Some` iff the key resolves, its fingerprint matches, its project equals the SNI's
/// claimed project ([R1]), and the owner re-bind holds. Sync — the O(1) control-store
/// lookup and const-time fingerprint compare. Built by the server over the `Store`, so
/// `jkbase-proxy` needs no `jkbase-control` dependency (mirrors [`WakeCallback`]). The
/// TLS-exporter channel-binding ([R-replay]) is checked edge-side before this runs.
pub type DbAuthCallback = Arc<dyn Fn(&str, &str, &str) -> Option<DbAuthOk> + Send + Sync>;

pub use jkbase_common::routing::DomainTarget;

/// All Active domains (running or hibernated): host-key → target. This is the
/// authority for "does this host exist + who owns it + which site", independent
/// of whether the VM is currently up. Maintained by the control plane.
pub type DomainMap = Arc<RwLock<HashMap<String, DomainTarget>>>;

/// Header the proxy uses to tell the agent which site to serve. Always stripped
/// from inbound requests and set only by the proxy, so it can't be spoofed.
pub const SITE_HEADER: &str = "x-jkbase-site";

pub fn new_routing_table() -> RoutingTable {
    Arc::new(RwLock::new(HashMap::new()))
}

pub fn new_domain_map() -> DomainMap {
    Arc::new(RwLock::new(HashMap::new()))
}

pub struct ProxyConfig {
    pub http_port: u16,
    pub https_port: Option<u16>,
    pub platform_domain: String,
    pub cert_manager: Option<Arc<tls::CertManager>>,
    pub api_addr: Option<String>,
    /// Local address of the tenant S3 object-store service. `storage.{domain}` is
    /// forwarded here (streamed). `None` disables the reserved host.
    pub storage_addr: Option<String>,
    /// Local address of the jkbase-Auth issuer service (P3). `auth.{domain}` is forwarded
    /// here. `None` disables the reserved host. Same in-process-loopback model as `storage_addr`.
    pub auth_addr: Option<String>,
    /// Loopback address of the jkbase-mail edge's HTTP listener (a separate, sandboxed process,
    /// not in-process like `storage_addr`). `mail.{domain}` — the send API and SES's SNS event
    /// posts — is forwarded here, streamed. `None` disables the reserved host.
    pub mail_addr: Option<String>,
    pub domains: Option<DomainMap>,
    pub activity_tracker: Option<ActivityTracker>,
    /// Wakes the project's APP VM — the one HTTP/WebSocket routing forwards to. Must resolve the
    /// app VM even for a dedicated-DB project: its IP is where the request is then sent.
    pub wake_callback: Option<WakeCallback>,
    /// Wakes whichever VM serves the project's managed DB — the sibling DB VM for a dedicated
    /// project, else the app VM — for the `jkbase-db` reach-plane edge only. Kept separate from
    /// [`Self::wake_callback`] so neither edge can be pointed at the other's VM. `None` (with
    /// `db_auth_callback`) disables the DB ingress.
    pub db_wake_callback: Option<DbWakeCallback>,
    /// TCP port tenant backends listen on (default 80). Configurable so an
    /// integration test can point `forward_request` at a local echo server.
    pub backend_port: u16,
    /// Idle-reap window for a spliced upgrade (WebSocket &c.); see
    /// [`jkbase_wsproxy::DEFAULT_RELAY_IDLE_TIMEOUT`].
    pub relay_idle_timeout: Duration,
    /// Cap on concurrent in-flight relayed upgrades on this (shared) edge — bounds
    /// the fds + relay tasks a flood of cheap WebSocket holds can pin.
    pub max_concurrent_upgrades: usize,
    /// Pre-bound `:80` listener from systemd socket activation (zero-bounce Phase 2). `None` ⇒
    /// [`serve`] binds `0.0.0.0:http_port` itself (local-dev / non-activated path).
    pub http_listener: Option<TcpListener>,
    /// Pre-bound `:443` listener from systemd socket activation. `None` ⇒ bind `0.0.0.0:https_port`.
    pub https_listener: Option<TcpListener>,
    /// Managed-DB reach-plane auth callback (server-built over the control store). `None`
    /// disables the DB ingress — a `jkbase-db`-ALPN connection is then dropped.
    pub db_auth_callback: Option<DbAuthCallback>,
    /// The live-relay registry, shared with the server's idle loop + revocation. `None`
    /// (with `db_auth_callback`) also disables the ingress.
    pub db_relay_registry: Option<Arc<db_relay::DbRelayRegistry>>,
    /// Total concurrent live DB relays (post-auth ceiling).
    pub db_max_concurrent: usize,
    /// Concurrent unauthenticated DB handshake→preamble reads ([R6]).
    pub db_preauth_max: usize,
    /// Concurrent unauthenticated preamble reads allowed from a SINGLE source IP ([R6]) —
    /// the per-IP dimension the global `db_preauth_max` lacks, so one host can't hold every
    /// preauth slot for the full preamble deadline and starve the DB reach plane platform-wide.
    pub db_preauth_per_ip_max: usize,
    /// Per-project live DB-relay cap.
    pub db_max_per_project: usize,
    /// The static edge (static-edge design, Part A). `None`: every request takes the VM path.
    pub static_edge: Option<edge::StaticEdge>,
    /// Calendars and contacts of the managed mailboxes, at `<mbx_id>.mail.{domain}`. `None`: these
    /// are names nobody has.
    pub mail_dav: Option<mail_dav::MailDavConfig>,
    /// Mail programs may ask `autoconfig.` and `autodiscover.{domain}` how to set themselves up; the
    /// API at `api_addr` answers. `false`: these are names like any other.
    pub mail_setup: bool,
    /// The public files address, `<project>.files.{domain}`. `None`: these are names nobody has.
    pub files: Option<files::FilesAddress>,
}

struct SharedState {
    routes: RoutingTable,
    domain: Arc<String>,
    api_addr: Arc<Option<String>>,
    storage_addr: Arc<Option<String>>,
    auth_addr: Arc<Option<String>>,
    mail_addr: Arc<Option<String>>,
    domains: Option<DomainMap>,
    activity: Option<ActivityTracker>,
    wake_cb: Option<WakeCallback>,
    backend_port: u16,
    relay_idle_timeout: Duration,
    /// Permits for in-flight relayed upgrades; a relay holds one for its lifetime.
    relay_permits: Arc<tokio::sync::Semaphore>,
    /// The managed-DB reach-plane edge, or `None` when the ingress is not configured.
    db_ingress: Option<Arc<db_ingress::DbIngress>>,
    static_edge: Option<edge::StaticEdge>,
    mail_dav: Option<mail_dav::MailDav>,
    mail_setup: bool,
    files: Option<files::FilesAddress>,
}

impl SharedState {
    /// The pace every visitor must keep while the host itself sends it a file. A connection may ask
    /// for both kinds and has one pace: with the static edge on, the edge's. Who is too slow is
    /// counted by whoever was sending.
    fn pace(&self) -> Option<Arc<dyn edge::visitor::Pace>> {
        let edge = self.static_edge.as_ref().map(edge::StaticEdge::pace);
        edge.or_else(|| self.files.as_ref().map(files::FilesAddress::pace))
    }

    /// A visit reached the app of `project_id`: its idle clock starts over. Only for one that did. A
    /// visit that is refused or whose wake fails used nothing, and if it counted, visitors would keep
    /// a VM that can't serve them from ever being put to sleep and started afresh.
    async fn record_activity(&self, project_id: &str) {
        if let Some(tracker) = &self.activity {
            let mut t = tracker.write().await;
            t.insert(project_id.to_string(), Instant::now());
        }
    }
}

/// Serve the data-plane proxy until `shutdown` is cancelled, then GRACEFULLY DRAIN in-flight
/// connections before returning (zero-bounce Phase 2). On cancel each accept loop stops accepting
/// (the systemd-owned listening socket stays open for the successor) and every live connection is
/// `graceful_shutdown()`-ed; `serve` returns once the last connection task is gone. The caller
/// bounds the total wait (see the `DRAIN_GRACE` watchdog in jkbase-server) so a slow tenant can't
/// stall the successor's start.
pub async fn serve(
    config: ProxyConfig,
    routes: RoutingTable,
    shutdown: CancellationToken,
) -> Result<()> {
    let http_listener = config.http_listener;
    let https_listener = config.https_listener;
    let http_port = config.http_port;
    let domain = Arc::new(config.platform_domain);
    let activity = config.activity_tracker;
    // Assemble the managed-DB reach-plane edge iff its auth + registry + DB wake are all
    // configured; otherwise a `jkbase-db`-ALPN connection is dropped at the demux.
    let db_ingress = match (
        config.db_auth_callback,
        config.db_relay_registry,
        config.db_wake_callback,
    ) {
        (Some(auth), Some(registry), Some(wake)) => Some(Arc::new(db_ingress::DbIngress {
            domain: domain.clone(),
            auth,
            wake,
            registry,
            activity: activity.clone(),
            backend_port: config.backend_port,
            global: Arc::new(tokio::sync::Semaphore::new(config.db_max_concurrent)),
            preauth: Arc::new(tokio::sync::Semaphore::new(config.db_preauth_max)),
            per_ip: db_ingress::PerIpLimiter::new(config.db_preauth_per_ip_max),
            per_project_max: config.db_max_per_project,
        })),
        _ => None,
    };
    let mail_dav = config
        .mail_dav
        .map(|dav| mail_dav::MailDav::new(dav, &domain, activity.clone()));
    let shared = Arc::new(SharedState {
        routes,
        domain,
        api_addr: Arc::new(config.api_addr),
        storage_addr: Arc::new(config.storage_addr),
        auth_addr: Arc::new(config.auth_addr),
        mail_addr: Arc::new(config.mail_addr),
        domains: config.domains,
        activity,
        wake_cb: config.wake_callback,
        backend_port: config.backend_port,
        relay_idle_timeout: config.relay_idle_timeout,
        relay_permits: Arc::new(tokio::sync::Semaphore::new(config.max_concurrent_upgrades)),
        db_ingress,
        static_edge: config.static_edge,
        mail_dav,
        mail_setup: config.mail_setup,
        files: config.files,
    });

    // [R-drain] A raw DB relay never EOFs on its own, so on shutdown force-close every live
    // one — otherwise each would pin the drain barrier below until the hard DRAIN_GRACE
    // process-exit. Their `RelayHooks.cancel` (the registry token) ends them promptly.
    if let Some(ingress) = &shared.db_ingress {
        let registry = ingress.registry.clone();
        let sd = shutdown.clone();
        tokio::spawn(async move {
            sd.cancelled().await;
            let n = registry.cancel_all();
            if n > 0 {
                info!(count = n, "force-closing db relays for drain");
            }
        });
    }

    // Drain barrier: every live connection task holds a clone of `conn_tx`. Once all accept loops
    // break (on cancel) and every connection finishes, the last sender drops and `conn_rx.recv()`
    // returns `None` = fully drained. (`serve_http_redirect`'s instant 301/ACME conns are NOT in
    // the barrier — they only need to stop accepting.)
    let (conn_tx, mut conn_rx) = mpsc::channel::<()>(1);

    if let (Some(https_port), Some(cert_manager)) = (config.https_port, config.cert_manager.clone())
    {
        let acceptor = TlsAcceptor::from(cert_manager.server_config());
        cert_manager.spawn_reconcile();

        let shared_tls = shared.clone();
        let https_shutdown = shutdown.clone();
        let https_tx = conn_tx.clone();
        let https = tokio::spawn(async move {
            if let Err(e) = serve_https(
                https_listener,
                https_port,
                acceptor,
                shared_tls,
                https_shutdown,
                https_tx,
            )
            .await
            {
                error!(error = %e, "HTTPS proxy error");
            }
        });

        let res = serve_http_redirect(
            http_listener,
            http_port,
            shared.domain.clone(),
            cert_manager,
            shutdown.clone(),
        )
        .await;
        let _ = https.await; // its accept loop has broken on cancel
        res?;
    } else {
        serve_http(
            http_listener,
            http_port,
            shared,
            shutdown.clone(),
            conn_tx.clone(),
        )
        .await?;
    }

    // Wait for in-flight connections to finish draining (caller bounds this).
    drop(conn_tx);
    let _ = conn_rx.recv().await;
    Ok(())
}

async fn proxy_request(
    shared: Arc<SharedState>,
    client: ClientInfo,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<ProxyBody>, hyper::Error> {
    let host = req
        .headers()
        .get("host")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");

    let hostname = request_hostname(host);
    let hostname = hostname.as_str();
    let subdomain = extract_subdomain(hostname, &shared.domain);

    // Route api.{domain} to the control plane (infra, never a tenant project).
    if subdomain.as_deref() == Some("api")
        && let Some(ref addr) = *shared.api_addr
    {
        return match forward_to_api(&shared, addr, client, req).await {
            Ok(resp) => Ok(resp),
            Err(e) => {
                error!(error = %e, "API forward failed");
                Ok(bad_gateway())
            }
        };
    }

    // Route storage.{domain} to the tenant object-store service (infra host, never a
    // tenant project). Same local-forward pattern as the API; the service verifies
    // SigV4 against its configured public host, so the Host rewrite here is harmless.
    if subdomain.as_deref() == Some("storage")
        && let Some(ref addr) = *shared.storage_addr
    {
        return match forward_to_api(&shared, addr, client, req).await {
            Ok(resp) => Ok(resp),
            Err(e) => {
                error!(error = %e, "object-store forward failed");
                Ok(bad_gateway())
            }
        };
    }

    // Route auth.{domain} to the jkbase-Auth issuer service (P3; infra host, never a tenant
    // project — `auth` is a RESERVED_LABEL). Same local-forward pattern as storage; the issuer
    // reads the project from the path + the `jkbk_` bearer, so the Host rewrite is harmless.
    if subdomain.as_deref() == Some("auth")
        && let Some(ref addr) = *shared.auth_addr
    {
        return match forward_to_api(&shared, addr, client, req).await {
            Ok(resp) => Ok(resp),
            Err(e) => {
                error!(error = %e, "jkbase-auth forward failed");
                Ok(bad_gateway())
            }
        };
    }

    // Route mail.{domain} to the jkbase-mail edge (infra host — `mail` is a RESERVED_LABEL). Same
    // local-forward pattern as storage: identity headers stripped and re-stamped, the body
    // streamed with no proxy-side cap, so a ~15 MiB raw send passes and the edge enforces its own
    // limit. The edge authenticates by mail key / SNS signature, never by Host.
    if subdomain.as_deref() == Some("mail")
        && let Some(ref addr) = *shared.mail_addr
    {
        return match forward_to_api(&shared, addr, client, req).await {
            Ok(resp) => Ok(resp),
            Err(e) => {
                error!(error = %e, "mail edge forward failed");
                Ok(bad_gateway())
            }
        };
    }

    // `<mbx_id>.mail.{domain}`: a mailbox plane's calendars and contacts, on the mail VM. Never a
    // tenant's site, so nothing below sees it.
    if let Some(dav) = &shared.mail_dav
        && dav.owns(hostname)
    {
        return Ok(dav.answer(hostname, client, req).await);
    }

    // `<project>.files.{domain}`: the project's public files, out of the object store. Never its site
    // or its VM.
    if let Some(files) = &shared.files
        && files.owns(hostname)
    {
        return Ok(files.answer(hostname, &req).await);
    }

    // Before the domain registry: a project that had one of these names from before they were
    // reserved must not be the one to say where people's mail passwords go.
    if shared.mail_setup
        && let Some(which) = mail_setup::setup_host(hostname, &shared.domain)
        && let Some(ref addr) = *shared.api_addr
    {
        return Ok(mail_setup::answer(&shared, addr, which, client, req).await);
    }

    // The platform's `/_jkbase/` control namespace is host→VM only: refuse it on EVERY tenant
    // host (project, custom, wildcard, and unknown alike) before resolving, stamping activity
    // or waking anything. 404, not 403, so a prober learns nothing. See `control_path`.
    if control_path::is_platform_control_path(req.uri().path()) {
        return Ok(not_found_plain());
    }

    // Host-key: bare apex/www both resolve to the "www" landing project.
    let host_key = match subdomain.as_deref() {
        None | Some("www") => "www".to_string(),
        Some(sub) => sub.to_string(),
    };

    // Resolve owner + site from the domain registry. A miss means the host is
    // not claimed by anyone → 404 (this replaces the old known_projects check).
    let on_platform = is_platform_host(hostname, &shared.domain);
    let resolved = if let Some(ref domains) = shared.domains {
        resolve_domain(&*domains.read().await, &host_key, on_platform)
    } else {
        None
    };
    let Some((host_key, target)) = resolved else {
        return Ok(not_found(&host_key));
    };
    let project_id = target.project_id;
    let site = target.site.as_deref();

    // Fast path: VM running. Routes are keyed by host-key too. Activity is recorded per project (the
    // VM), not per host, and before the table is unlocked: a hibernation has to lock it to take the
    // route away, so whoever finds a route has stamped it before the VM goes to sleep.
    let backend_ip = {
        let table = shared.routes.read().await;
        let ip = table.get(&host_key).cloned();
        if ip.is_some() {
            shared.record_activity(&project_id).await;
        }
        ip
    };

    if let Some(ip) = backend_ip {
        return Ok(edge::answer_running(&shared, &ip, &project_id, site, client, req).await);
    }

    // Known but not running. Its static files need no VM.
    if let Some(resp) = edge::answer_sleeping(&shared, &project_id, site, &req).await {
        return Ok(resp);
    }

    // Wake the owning project, then forward.
    let Some(ref cb) = shared.wake_cb else {
        return Ok(not_found(&host_key));
    };

    info!(project = %project_id, host = %host_key, "waking hibernated project");
    match (cb)(project_id.clone()).await {
        Ok(ip) => {
            shared.record_activity(&project_id).await;
            match forward_request(&shared, &ip, &project_id, site, client, req).await {
                Ok(resp) => Ok(resp),
                Err(e) => {
                    error!(project = %project_id, error = %e, "backend failed after wake");
                    Ok(bad_gateway())
                }
            }
        }
        Err(WakeError::OverQuota(reason)) => {
            info!(project = %project_id, %reason, "refusing wake: over quota");
            Ok(payment_required(&reason))
        }
        Err(WakeError::Unavailable(e)) => {
            error!(project = %project_id, error = %e, "failed to wake project");
            Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Content-Type", "text/plain")
                .header("Retry-After", "5")
                .body(full_body("project is starting up, please retry"))
                .unwrap())
        }
        Err(WakeError::RateLimited(reason)) => {
            // Throttled (per-project backoff / plane rate cap) — same client-facing shape as a
            // transient failure: retry shortly.
            info!(project = %project_id, %reason, "refusing wake: rate limited");
            Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Content-Type", "text/plain")
                .header("Retry-After", "5")
                .body(full_body("project is starting up, please retry"))
                .unwrap())
        }
        Err(WakeError::Gone(reason)) => {
            // No deployable content — don't pretend it's "starting up" (it never will
            // be) and don't send a short Retry-After that makes clients hammer.
            info!(project = %project_id, %reason, "refusing wake: project has no deployment");
            Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header("Content-Type", "text/plain")
                .body(full_body(
                    "This project has no active deployment. Redeploy it to bring it back online.",
                ))
                .unwrap())
        }
    }
}
