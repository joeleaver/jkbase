//! The agent's HTTP request handler: host-only control endpoints, then the tenant's routes,
//! functions and static sites.

use crate::AgentState;
use crate::backends::{
    AgentBody, box_full, full_body, invoke_function, not_found_response, proxy_to_server,
    upgrade_required_response,
};
use crate::clock;
use crate::db_engine::{DbHttpOp, handle_db_query, handle_db_rewrite_covers};
use crate::db_reach::{handle_db_backup, handle_db_splice};
use crate::db_restore::handle_db_restore;
use crate::disk_check::NotANumber;
use crate::static_server;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, Response, StatusCode};
use jkbase_common::disk_check::DISK_FIELD;
use jkbase_common::logs::LOGS_WAIT;
use jkbase_routing::{
    Caller, ControlEndpoint, Decision, Method, Request as RoutingRequest, StaticRoot,
};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

pub(crate) async fn handle_request(
    state: Arc<AgentState>,
    req: Request<hyper::body::Incoming>,
    from_guest: bool,
) -> Result<Response<AgentBody>, hyper::Error> {
    let path = req.uri().path().to_string();

    // [R3] Control endpoints are for the HOST (reached over the VM's eth0), never the in-VM
    // tenant app nor the public. See [`control_request_refused`].
    if control_request_refused(&path, from_guest, req.headers()) {
        return Ok(box_full(not_found_response()));
    }

    // Who answers is `jkbase_routing`'s decision (shared with the host proxy, so the two
    // cannot disagree); this loop does the I/O. The proxy sets X-Jkbase-Site (stripped from
    // inbound, so trusted) when the request's hostname is bound to a site.
    let request = RoutingRequest {
        caller: Caller::Vm,
        method: routing_method(req.method()),
        path: &path,
        upgrade: jkbase_wsproxy::is_upgrade_request(req.headers()),
        host_site: req
            .headers()
            .get("x-jkbase-site")
            .and_then(|v| v.to_str().ok()),
    };
    let mut decision = state.tables.decide(&request);
    loop {
        return match decision {
            Decision::Platform(endpoint) => control_endpoint(state.clone(), endpoint, req).await,
            // A SERVER route with no running backend falls through to whatever is next.
            Decision::Server { name, resume } => {
                match state.containers.get_server_for_route(name) {
                    Some(target) => Ok(proxy_to_server(target, req).await),
                    None => {
                        decision = state.tables.resume(&request, resume);
                        continue;
                    }
                }
            }
            Decision::Function { name, legacy } => {
                if !state.functions.has_function(name) {
                    return Ok(box_full(not_found_response()));
                }
                // Own the name so nothing borrows `state` or `path` across the move of `req`.
                let name = name.to_string();
                if legacy {
                    info!(function = %name, path = %path, "routing to function");
                } else {
                    info!(function = %name, path = %path, "routing to function (route)");
                }
                Ok(box_full(invoke_function(state.clone(), &name, req).await))
            }
            Decision::UpgradeRequired => Ok(box_full(upgrade_required_response())),
            Decision::Static(target) => match target.root {
                StaticRoot::Site(site) => static_server::handle_static_with_path(
                    &state.serve_dir.join(site.dir_name()),
                    target.rest,
                    req.uri(),
                    target.spa,
                    &static_server::ReqConds::from_headers(req.headers()),
                )
                .await
                .map(|r| box_full(static_server::add_headers(r, &target))),
                // The deployment root, which holds the host-internal `_`-prefixed control
                // files (`_servers/*.json` carries the app env, plus `_routes`/`_sites`/
                // `_layers`/`_layerpaths`/`_functions`) — so `handle_static` refuses any
                // request that resolves onto a `_`-prefixed top-level entry, keeping tenant
                // config off the public surface. (Site roots `_site_<name>/` are served above,
                // where `_`-prefixed framework dirs like `_next/` remain legitimate.)
                StaticRoot::Image => static_server::handle_static(&state.serve_dir, req)
                    .await
                    .map(|r| box_full(static_server::add_headers(r, &target))),
            },
            // Only `Caller::Edge` is ever sent to the VM; this IS the VM.
            Decision::Vm(reason) => {
                error!(?reason, path = %path, "routing sent the VM's own request to the VM");
                Ok(box_full(not_found_response()))
            }
        };
    }
}

fn routing_method(method: &hyper::Method) -> Method {
    match *method {
        hyper::Method::GET => Method::Get,
        hyper::Method::HEAD => Method::Head,
        _ => Method::Other,
    }
}

/// One of the agent's own `/_jkbase/*` control endpoints, already fenced to the host.
async fn control_endpoint(
    state: Arc<AgentState>,
    endpoint: ControlEndpoint,
    req: Request<hyper::body::Incoming>,
) -> Result<Response<AgentBody>, hyper::Error> {
    Ok(match endpoint {
        ControlEndpoint::Health => box_full(health_response(&state, &req)),
        ControlEndpoint::Db => box_full(handle_db_splice(state, req).await),
        ControlEndpoint::DbBackup => box_full(handle_db_backup(state, req).await),
        ControlEndpoint::DbRestore => box_full(handle_db_restore(state, req).await),
        ControlEndpoint::DbQuery => box_full(handle_db_query(state, req, DbHttpOp::Query).await),
        ControlEndpoint::DbSchema => box_full(handle_db_query(state, req, DbHttpOp::Schema).await),
        ControlEndpoint::DbStatus => box_full(handle_db_query(state, req, DbHttpOp::Status).await),
        ControlEndpoint::DbRewriteCovers => box_full(handle_db_rewrite_covers(state, req).await),
        ControlEndpoint::Sync => {
            // sync(2) can take as long as the disks need to flush: run it on the blocking
            // pool, never on a runtime worker (a few concurrent syncs would stall every
            // connection).
            // SAFETY: sync(2) takes no arguments and touches no memory of ours.
            let _ = tokio::task::spawn_blocking(|| unsafe { libc::sync() }).await;
            Response::builder()
                .status(StatusCode::OK)
                .body(full_body("{\"synced\":true}"))
                .unwrap()
        }
        ControlEndpoint::ResyncClock => box_full(resync_clock_response(req).await),
        ControlEndpoint::Logs => box_full(logs_response(&state, &req).await),
        ControlEndpoint::WrongPasswords => {
            box_full(wrong_passwords_response(&state.log_sink, req.uri()))
        }
    })
}

/// Whether a `/_jkbase/*` request must be refused (404, not 403, so a prober can't even confirm
/// the endpoint exists) before any control handler runs. Two fences, each defense in depth atop
/// the other and atop each endpoint's own auth (the `/_jkbase/db*` splice secret):
///
/// - **from inside the guest** — the in-VM tenant app, over loopback or its own eth0 address
///   (see `serve::from_inside_guest`), which must never drive its own agent;
/// - **edge-forwarded** — a request bearing any of [`jkbase_common::EDGE_STAMPED_HEADERS`],
///   which the public proxy stamps on everything it forwards and no host→agent caller sends.
///   The proxy already refuses the whole namespace; this closes it again here should the two
///   ever disagree on what a path means. Edge-forwarded and host calls both arrive over eth0
///   from the host's bridge address, so only the stamp tells them apart.
///
/// Anything else under `/_jkbase/` that is not a control endpoint (a tenant's own
/// `[mail.inbound] route = "/_jkbase/mail"`, which the host POSTs to directly) falls through to
/// the tenant routes as before.
pub(crate) fn control_request_refused(
    path: &str,
    from_guest: bool,
    headers: &hyper::HeaderMap,
) -> bool {
    if !path.starts_with("/_jkbase/") {
        return false;
    }
    from_guest
        || jkbase_common::EDGE_STAMPED_HEADERS
            .iter()
            .any(|h| headers.contains_key(*h))
}

/// The agent's own state, from memory. Asked with `?disk=<number>` also the data disk's
/// ([`crate::disk_check`]); without it, or in a VM that has none, nothing more is said or done.
/// Not `async`, and without a look at any disk: whatever hangs in this VM, the host gets its answer.
fn health_response<B>(state: &AgentState, req: &Request<B>) -> Response<Full<Bytes>> {
    let asked = match *req.method() {
        hyper::Method::GET => state.disk.asked(req.uri().query()),
        _ => Ok(None),
    };
    let disk = match asked {
        Ok(disk) => disk,
        Err(NotANumber) => {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::from("disk= takes one whole number\n")))
                .unwrap();
        }
    };
    let functions = state.functions.list_functions();
    let servers = state.containers.status();
    let mut body = serde_json::json!({
        "status": "ok",
        "pid": std::process::id(),
        "serve_dir": state.serve_dir.display().to_string(),
        "functions_loaded": functions,
        "functions_dir_exists": state.functions_dir_exists,
        "functions_dir": state.functions_dir.display().to_string(),
        "servers": servers,
        // Echoed so the host's VM re-adoption path can detect agent-protocol skew at adopt
        // time and force-recycle instead of re-adopting an incompatible old agent (§9).
        "agent_protocol": jkbase_common::AGENT_PROTOCOL_VERSION,
    });
    if let Some(disk) = disk {
        body[DISK_FIELD] = serde_json::json!(disk);
    }
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header(
            jkbase_common::AGENT_PROTOCOL_HEADER,
            jkbase_common::AGENT_PROTOCOL_VERSION.to_string(),
        )
        .body(Full::new(Bytes::from(
            serde_json::to_vec_pretty(&body).unwrap(),
        )))
        .unwrap()
}

/// Re-discipline the guest wall clock on demand by stepping CLOCK_REALTIME straight
/// to the host's PTP time. The host POSTs this right after resuming a restored
/// snapshot — the guest clock is frozen at snapshot time, so it lags by the paused
/// duration; stepping it now (rather than waiting for chrony's next poll) means the
/// first request after wake already sees correct time. chrony keeps disciplining.
pub(crate) async fn resync_clock_response(
    _req: Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let r = clock::resync_now();
    if r.ok {
        info!(detail = %r.detail, "clock resynced (direct PHC step)");
    } else {
        error!(detail = %r.detail, "clock resync failed");
    }
    let body = serde_json::json!({ "ok": r.ok, "detail": r.detail });
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
        .unwrap()
}

pub(crate) async fn logs_response(
    state: &AgentState,
    req: &Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let param = |key: &str| number_in_query(req.uri(), key);

    // `since` (incremental cursor) takes precedence over `limit` (tail). Read the
    // unified sink directly: it carries both server output and function egress
    // events under one `(boot_id, seq)` cursor space.
    let lines = if let Some(since) = param("since=") {
        // Only the host that knows this boot waits: another boot's `since` says nothing about the
        // lines here, and it has to hear of the new one now.
        let known = in_query(req.uri(), "boot=") == Some(state.log_sink.boot_id());
        match param("wait=").filter(|_| known) {
            Some(secs) => {
                let wait = Duration::from_secs(secs).min(LOGS_WAIT);
                state.log_sink.wait_for_logs(since, wait).await
            }
            None => state.log_sink.get_logs_since(since).await,
        }
    } else {
        let limit = param("limit=").unwrap_or(200) as usize;
        state.log_sink.get_logs(limit).await
    };

    let resp = jkbase_common::logs::LogsResponse {
        boot_id: state.log_sink.boot_id().to_string(),
        lines,
        waits: true,
    };
    json_response(&resp)
}

/// Wrong passwords at the mail ports. Empty in a VM without a mail server.
pub(crate) fn wrong_passwords_response(
    sink: &crate::log_sink::LogSink,
    uri: &hyper::Uri,
) -> Response<Full<Bytes>> {
    let since = number_in_query(uri, "since=").unwrap_or(0);
    json_response(&sink.wrong_passwords.since(since, sink.boot_id()))
}

fn in_query<'a>(uri: &'a hyper::Uri, key: &str) -> Option<&'a str> {
    let mut params = uri.query().unwrap_or("").split('&');
    params.find_map(|p| p.strip_prefix(key))
}

fn number_in_query(uri: &hyper::Uri, key: &str) -> Option<u64> {
    in_query(uri, key)?.parse().ok()
}

fn json_response(body: &impl serde::Serialize) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(body).unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(body)))
        .unwrap()
}

#[cfg(test)]
mod tests;
