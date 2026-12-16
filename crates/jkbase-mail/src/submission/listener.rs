//! Putting submission together: its protocol limits, its accept-time pool and the `:587` accept
//! loop, on the HTTP API's own [`ApiState`] (policy client, spool, send pool, key gate), so both
//! ways in share every budget.

use std::sync::Arc;
use std::time::Duration;

use jkbase_common::mail_edge::{MAX_MESSAGE_BYTES, MAX_RECIPIENTS};
use tokio::net::TcpListener;
use tokio::sync::watch;

use super::SubmissionHandler;
use crate::api::{ApiState, Pool, PoolLimits};
use crate::smtp::{self, SmtpConfig};

#[derive(Clone, Debug)]
pub struct SubmissionOptions {
    /// Our name in the banner and EHLO.
    pub hostname: String,
    /// Sessions at once, from all VMs together.
    pub max_connections: usize,
    /// Sessions at once from one VM address (before and after its project is known).
    pub per_vm: usize,
    /// Sessions at once of one tenant, from all its VMs, once the server has named it.
    pub per_tenant: usize,
    pub drain_grace: Duration,
}

/// Protocol limits. Tighter than the MX's: the client is an app on the same host, not a remote
/// MTA on a slow link, so a session that stalls is holding a slot, not waiting on the network.
pub fn config(opts: &SubmissionOptions) -> SmtpConfig {
    let mut cfg = SmtpConfig::new(opts.hostname.clone(), MAX_MESSAGE_BYTES);
    cfg.max_recipients = MAX_RECIPIENTS;
    cfg.max_messages = 50;
    cfg.max_commands = 50 * (MAX_RECIPIENTS + 4) + 10;
    cfg.command_timeout = Duration::from_secs(60);
    cfg.data_timeout = Duration::from_secs(60);
    cfg.data_deadline = Duration::from_secs(300);
    cfg.session_deadline = Duration::from_secs(600);
    cfg.drain_grace = opts.drain_grace;
    cfg
}

/// The accept-time pool counts sessions per VM address and in all; it holds no bytes (DATA is
/// charged to the tenant in the API's send pool, see the module docs).
pub fn pool(opts: &SubmissionOptions) -> Arc<Pool> {
    Pool::new(PoolLimits {
        total_bytes: 0,
        total_requests: opts.max_connections,
        client_bytes: 0,
        client_requests: opts.per_vm,
        process_bytes: 0,
        client_process_bytes: 0,
    })
}

/// Serve submission on `listener` until `stop`, then drain.
pub async fn run(
    listener: TcpListener,
    opts: SubmissionOptions,
    st: Arc<ApiState>,
    stop: watch::Receiver<bool>,
) {
    let handler = Arc::new(SubmissionHandler::new(st, &opts));
    tracing::info!(hostname = %opts.hostname, max_connections = opts.max_connections,
        per_vm = opts.per_vm, per_tenant = opts.per_tenant, "submission: listening");
    smtp::serve(
        listener,
        Arc::new(config(&opts)),
        handler,
        None,
        pool(&opts),
        stop,
    )
    .await;
}
