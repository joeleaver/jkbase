//! Managed-DB readiness: the loopback `/health` probe, and the cold-boot gate that holds a
//! project's app servers until its database actually serves.
//!
//! Why a gate: apps used to be spawned BEFORE the DB (and, on the dedicated tier, before the
//! sibling DB VM is even booted — the host boots it only once this agent answers), so an app's
//! first connection raced rhypedb's open/WAL replay and failed for no reason the tenant could
//! see. rhypedb answers `GET /health` with 200 only once the database is open and BOTH
//! listeners (HTTP 4200, native wire 4201) are bound, so a 200 there is the readiness signal —
//! stronger than a bare TCP connect, which the dedicated-tier loopback leg accepts before the DB
//! VM is up.
//!
//! The gate runs once, at cold boot. A snapshot restore resumes processes mid-flight and never
//! re-enters `main`, so wake does not re-gate (the DB and apps resume together). The DB can still
//! restart later (crash respawn, `/_jkbase/restore`); apps must handle reconnects — the gate is a
//! start-order guarantee, not a liveness one.

use crate::log_sink::LogSink;
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::RwLock;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Source name the gate's own lines carry in the project log stream (`jkbase logs`). The managed
/// DB's reserved server name, so an operator reads "the database is not ready" against the DB —
/// the host rejects a tenant server with this name, so it can't be impersonated.
const LOG_SOURCE: &str = crate::container_supervisor::DB_SERVER_NAME;

/// Timing of the cold-boot gate.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GateTiming {
    /// How long the DB may take to first serve `/health` before the boot is reported as a
    /// failure (log line + `/_jkbase/health`). Apps stay held past it; probing continues.
    pub(crate) bound: Duration,
    /// Probe cadence within the bound.
    pub(crate) fast_interval: Duration,
    /// Probe cadence once the bound has passed (the DB is late; don't spin).
    pub(crate) slow_interval: Duration,
    /// Per-probe ceiling on connect + response, so a wedged listener can't stall the loop.
    pub(crate) probe_timeout: Duration,
}

impl GateTiming {
    /// 120s covers the slow legitimate paths: a dedicated-tier DB VM cold boot (booted by the
    /// host only after this agent answers, then woken through the gateway) and WAL replay of a
    /// large database. 2 probes/s stays far under the host DB gateway's per-source rate limit.
    pub(crate) const BOOT: Self = Self {
        bound: Duration::from_secs(120),
        fast_interval: Duration::from_millis(500),
        slow_interval: Duration::from_secs(5),
        probe_timeout: Duration::from_secs(2),
    };
}

/// The gate's state, reported verbatim as `db_start_gate` in `/_jkbase/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum DbStartGate {
    /// The project has no managed database; apps start immediately.
    NotConfigured,
    /// Waiting, within the bound, for the DB's first healthy `/health`. Apps are held.
    Waiting,
    /// The DB served `/health` and the apps have been started.
    Ready,
    /// The bound passed without a healthy `/health`. Apps are held; probing continues and
    /// starts them if the DB comes up later.
    Unavailable { waited_secs: u64 },
    /// The DB could not be started at all (missing schema, engine spawn failure). Apps are held
    /// for good: a redeploy is the only way forward.
    Failed { error: String },
}

/// Shared, observable gate state (read by `/_jkbase/health`, written by the boot stage).
#[derive(Debug)]
pub(crate) struct DbGate {
    state: RwLock<DbStartGate>,
}

impl DbGate {
    pub(crate) fn new(initial: DbStartGate) -> Self {
        Self {
            state: RwLock::new(initial),
        }
    }

    pub(crate) fn get(&self) -> DbStartGate {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set(&self, next: DbStartGate) {
        *self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }

    /// The DB could not be started: record it, surface it in the project log stream, and leave
    /// the apps held (never start them against a database that does not exist).
    pub(crate) async fn fail(&self, logs: &LogSink, error: String) {
        error!(error = %error, "managed database failed to start; app servers are not started");
        logs.push(
            LOG_SOURCE,
            "stderr",
            format!(
                "jkbase: the managed database failed to start ({error}); \
                 the app servers were not started. Redeploy to retry."
            ),
        )
        .await;
        self.set(DbStartGate::Failed { error });
    }

    /// Wait until the DB at `addr` serves a healthy `/health`. Past `timing.bound` the boot is
    /// surfaced as failed (log stream + gate state) but the wait continues at the slow cadence,
    /// so a late DB still gets its apps started. Returns only once the DB is ready.
    pub(crate) async fn await_ready(&self, addr: SocketAddr, timing: GateTiming, logs: &LogSink) {
        self.set(DbStartGate::Waiting);
        let started = Instant::now();
        let deadline = started + timing.bound;
        let mut overran = false;
        while !db_health_probe(addr, timing.probe_timeout).await {
            if !overran && Instant::now() >= deadline {
                overran = true;
                let waited_secs = timing.bound.as_secs();
                error!(
                    waited_secs,
                    "managed database not ready within the bound; app servers held"
                );
                logs.push(
                    LOG_SOURCE,
                    "stderr",
                    format!(
                        "jkbase: the managed database did not become ready within {waited_secs}s; \
                         the app servers are held until it serves /health"
                    ),
                )
                .await;
                self.set(DbStartGate::Unavailable { waited_secs });
            }
            let interval = if overran {
                timing.slow_interval
            } else {
                timing.fast_interval
            };
            tokio::time::sleep(interval).await;
        }
        let waited_ms = started.elapsed().as_millis() as u64;
        if overran {
            warn!(
                waited_ms,
                "managed database became ready after the bound; starting app servers"
            );
            logs.push(
                LOG_SOURCE,
                "stderr",
                format!(
                    "jkbase: the managed database became ready after {}s; starting the app servers",
                    waited_ms / 1000
                ),
            )
            .await;
        } else {
            info!(waited_ms, "managed database ready; starting app servers");
        }
        self.set(DbStartGate::Ready);
    }
}

/// Poll the DB's `/health` at `addr` until it serves 200 or `timeout` passes.
pub(crate) async fn wait_db_healthy(addr: SocketAddr, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if db_health_probe(addr, GateTiming::BOOT.probe_timeout).await {
            return true;
        }
        tokio::time::sleep(GateTiming::BOOT.fast_interval).await;
    }
    false
}

/// One `GET /health` against the DB at `addr`; true only on a 200 within `timeout`.
pub(crate) async fn db_health_probe(addr: SocketAddr, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, probe_once(addr))
        .await
        .unwrap_or(false)
}

async fn probe_once(addr: SocketAddr) -> bool {
    let Ok(stream) = tokio::net::TcpStream::connect(addr).await else {
        return false;
    };
    let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
    else {
        return false;
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let Ok(req) = Request::builder()
        .method("GET")
        .uri("/health")
        .header("host", addr.ip().to_string())
        .body(Full::new(Bytes::new()))
    else {
        return false;
    };
    matches!(sender.send_request(req).await, Ok(r) if r.status() == StatusCode::OK)
}

#[cfg(test)]
#[path = "db_ready_tests.rs"]
mod tests;
