//! Starting the project's app servers at cold boot — behind the managed-DB start gate
//! ([`crate::db_ready`]) when the project has a database — and the supervisor's health loop.

use crate::container_supervisor::ContainerSupervisor;
use crate::db_reach::{app_db_env, db_loopback_http_addr};
use crate::db_ready::{DbGate, GateTiming};
use crate::log_sink::LogSink;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tracing::error;

/// How the managed DB came out of boot, as far as the apps are concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AppDb {
    /// No managed database: start the apps now, with no DB env.
    NotConfigured,
    /// The DB (co-located) or the loopback leg to it (dedicated) was started: wait for it to
    /// serve, then start the apps with its connection info.
    Started,
    /// A database is declared but could not be started: never start the apps against it.
    Failed(String),
}

/// The supervisor's 5s health/respawn loop, spawned at most once — as soon as there is
/// anything to supervise (the DB first, or the apps once the gate opens).
pub(crate) struct HealthLoop {
    containers: Arc<ContainerSupervisor>,
    started: AtomicBool,
}

impl HealthLoop {
    pub(crate) fn new(containers: Arc<ContainerSupervisor>) -> Self {
        Self {
            containers,
            started: AtomicBool::new(false),
        }
    }

    pub(crate) async fn ensure_running(&self) {
        if !self.containers.is_supervising().await || self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let containers = self.containers.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                containers.run_health_checks().await;
            }
        });
    }
}

/// Start the tenant app servers once the DB allows it (see [`AppDb`]). Run as a background
/// task when a DB is configured, so the agent's :80 (which the host waits on — and, on the
/// dedicated tier, waits on BEFORE booting the DB VM) is never held behind the database.
pub(crate) async fn start_app_servers(
    containers: Arc<ContainerSupervisor>,
    health: Arc<HealthLoop>,
    gate: Arc<DbGate>,
    logs: Arc<LogSink>,
    db: AppDb,
) {
    let platform_env = match db {
        AppDb::NotConfigured => Vec::new(),
        AppDb::Started => {
            gate.await_ready(db_loopback_http_addr(), GateTiming::BOOT, &logs)
                .await;
            app_db_env().to_vec()
        }
        AppDb::Failed(e) => {
            gate.fail(&logs, e).await;
            return;
        }
    };
    if let Err(e) = containers.start_all(&platform_env).await {
        error!(error = %e, "failed to start server containers");
    }
    health.ensure_running().await;
}
