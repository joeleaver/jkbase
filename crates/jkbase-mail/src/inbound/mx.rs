//! Putting the MX together: the resolver, the `mx.` certificate, the inbound spool, the
//! dispatcher and the `:25` accept loop, all stopping on one signal.

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use mail_auth::MessageAuthenticator;
use mail_auth::hickory_resolver::config::{NameServerConfig, ResolverConfig, ResolverOpts};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};

use super::InboundHandler;
use super::auth::MailAuthenticator;
use super::dispatch::Dispatcher;
use super::mailbox::dispatch::MailboxDispatcher;
use super::mailbox::spool::MailboxSpool;
use super::policy::InboundPolicy;
use super::spool::InboundSpool;
use crate::api::{Pool, PoolLimits};
use crate::smtp::{self, SmtpConfig, TlsSource};
use crate::spool_budget::SpoolBudget;
use jkbase_common::mail_inbound::MAX_INBOUND_MESSAGE_BYTES;

/// How often the `mx.` certificate is fetched again (it renews days before expiry).
const TLS_REFRESH: Duration = Duration::from_secs(3600);
/// While there's none, ask this often (the server issues it on first need).
const TLS_RETRY: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct MxOptions {
    /// `mx.{domain}`.
    pub hostname: String,
    /// The inbound spool's own directory.
    pub spool_dir: PathBuf,
    /// Sessions at once, and from one address (IPv6 by /64).
    pub max_connections: usize,
    pub per_ip: usize,
    /// Message bytes held in memory by all sessions together.
    pub memory_bytes: usize,
    pub drain_grace: Duration,
    /// ARC sealers whose passing chain overrides a DMARC reject.
    pub trusted_sealers: Vec<String>,
    /// Resolvers for SPF/DKIM/DMARC; empty: the system's.
    pub dns_servers: Vec<IpAddr>,
}

/// What one session can hold at most: twice the largest message (a session reserves twice what
/// it reads, see the session), in the pool's 64 KiB steps.
const SESSION_BYTES: usize = 2 * (MAX_INBOUND_MESSAGE_BYTES as usize + 64 * 1024);

/// The session memory pool: [`MxOptions::memory_bytes`] in all, an eighth per address so one
/// sender can't starve the rest, but never less than one largest message per address: below
/// that, a message the `SIZE` we advertise allows would get `452` forever, and its sender would
/// retry for days before bouncing it.
pub fn pool(opts: &MxOptions) -> anyhow::Result<Arc<Pool>> {
    anyhow::ensure!(
        opts.memory_bytes >= SESSION_BYTES,
        "--smtp-memory-mib must hold one largest message twice ({} MiB)",
        SESSION_BYTES.div_ceil(1 << 20)
    );
    Ok(Pool::new(PoolLimits {
        total_bytes: opts.memory_bytes,
        total_requests: opts.max_connections,
        client_bytes: (opts.memory_bytes / 8).max(SESSION_BYTES),
        client_requests: opts.per_ip,
        process_bytes: 0,
        client_process_bytes: 0,
    }))
}

pub fn authenticator(opts: &MxOptions) -> anyhow::Result<MailAuthenticator> {
    let inner = if opts.dns_servers.is_empty() {
        MessageAuthenticator::new_system_conf().context("reading the system resolver config")?
    } else {
        let servers = opts
            .dns_servers
            .iter()
            .map(|ip| NameServerConfig::udp_and_tcp(*ip))
            .collect();
        let mut o = ResolverOpts::default();
        o.timeout = Duration::from_secs(5);
        o.attempts = 2;
        MessageAuthenticator::new(ResolverConfig::from_parts(None, vec![], servers), o)
            .context("building the resolver")?
    };
    Ok(MailAuthenticator::new(
        inner,
        &opts.hostname,
        opts.trusted_sealers.clone(),
    ))
}

/// Keep `tls` holding the server's current `mx.` certificate.
pub async fn refresh_tls(
    policy: Arc<dyn InboundPolicy>,
    tls: Arc<TlsSource>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let wait = match policy.mx_tls().await {
            Ok(Some(c)) => match tls.install_pem(&c.cert_chain_pem, &c.key_pem) {
                Ok(true) => {
                    tracing::info!("mx: STARTTLS certificate installed");
                    TLS_REFRESH
                }
                Ok(false) => TLS_REFRESH,
                Err(e) => {
                    tracing::error!(error = %e, "mx: the certificate the server gave is unusable");
                    TLS_RETRY
                }
            },
            Ok(None) => {
                if !tls.available() {
                    tracing::info!("mx: no certificate yet; STARTTLS not offered");
                }
                TLS_RETRY
            }
            Err(e) => {
                tracing::warn!(error = %e, "mx: fetching the certificate failed");
                TLS_RETRY
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stop.changed() => return,
        }
    }
}

/// Run the MX on `listener` until `stop`, then drain. The budget is the one the outbound spool
/// uses, so both count against one host ceiling.
pub async fn run(
    listener: TcpListener,
    opts: MxOptions,
    policy: Arc<dyn InboundPolicy>,
    budget: Arc<SpoolBudget>,
    stop: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let pool = pool(&opts)?;
    let spool = Arc::new(
        InboundSpool::open(&opts.spool_dir, budget.clone())
            .await
            .context("opening the inbound spool")?,
    );
    // Mailboxes' trouble is not the apps': without it, mailbox mail waits at its senders.
    let mailboxes = MailboxSpool::open(opts.spool_dir.join("mailbox"), budget.clone())
        .await
        .map(Arc::new)
        .inspect_err(|e| {
            tracing::error!(error = %format!("{e:#}"),
                "mx: the mailbox spool can't be opened; mailboxes take and deliver no mail")
        })
        .ok();
    let auth = Arc::new(authenticator(&opts)?);
    let wake = Arc::new(Notify::new());
    let mut handler = InboundHandler::new(
        opts.hostname.clone(),
        policy.clone(),
        auth,
        spool.clone(),
        budget,
        wake.clone(),
    );
    if let Some(m) = &mailboxes {
        handler = handler.with_mailboxes(m.clone());
    }
    let mut cfg = SmtpConfig::new(opts.hostname.clone(), MAX_INBOUND_MESSAGE_BYTES);
    cfg.drain_grace = opts.drain_grace;
    let tls = TlsSource::new();
    let refresher = tokio::spawn(refresh_tls(policy.clone(), tls.clone(), stop.clone()));
    let mailbox_dispatcher = mailboxes
        .map(|m| tokio::spawn(MailboxDispatcher::new(m, policy.clone()).run(stop.clone())));
    let dispatcher = tokio::spawn(Dispatcher::new(spool, policy, wake).run(stop.clone()));
    tracing::info!(hostname = %opts.hostname, max_connections = opts.max_connections,
        "mx: listening");
    smtp::serve(
        listener,
        Arc::new(cfg),
        Arc::new(handler),
        Some(tls),
        pool,
        stop,
    )
    .await;
    // `stop` is set: the dispatcher cuts its deliveries in flight (each copy stays spooled and
    // is tried again) and returns.
    refresher.abort();
    let _ = dispatcher.await;
    if let Some(d) = mailbox_dispatcher {
        let _ = d.await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(memory_mib: usize) -> MxOptions {
        MxOptions {
            hostname: "mx.test".into(),
            spool_dir: PathBuf::new(),
            max_connections: 500,
            per_ip: 10,
            memory_bytes: memory_mib << 20,
            drain_grace: Duration::from_secs(20),
            trusted_sealers: vec![],
            dns_servers: vec![],
        }
    }

    /// One sender alone can always hold a largest message twice over (the session's charge),
    /// with the defaults and with a pool too small to give an eighth that much.
    #[test]
    fn one_address_can_hold_the_largest_message() {
        for mib in [384, 64] {
            let pool = pool(&opts(mib)).unwrap();
            let mut t = pool
                .enter(crate::api::ClientId::from_ip("192.0.2.1".parse().unwrap()))
                .unwrap();
            for _ in 0..(SESSION_BYTES / (64 * 1024)) {
                t.reserve(64 * 1024).unwrap();
            }
        }
        assert!(pool(&opts(32)).is_err(), "too small to take one message");
    }
}
