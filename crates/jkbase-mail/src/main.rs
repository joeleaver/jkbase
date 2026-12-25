//! `jkbase-mail`: the managed-mail edge process (docs/managed-mail-design.md §3). Serves the send
//! API on loopback (behind `jkbase-proxy`, which terminates TLS for `mail.{domain}`), runs the
//! delivery worker over the durable spool, and pulls SES events from its SQS queue. Every policy
//! decision is asked of `jkbase-server` over `--policy-socket`.
//!
//! With `--smtp-hostname` it is also the inbound MX (M4): `:25` comes from systemd
//! (`jkbase-mail-smtp.socket`, so a restart never refuses a connection) or, for tests and
//! development, from `--smtp-listen`.
//!
//! With `--submission-hostname` it also takes SMTP submission from tenant VMs on the host gateway
//! (M3): `172.16.0.1:587` from systemd (`jkbase-mail-submission.socket`; the unit's own
//! `IPAddressDeny` would refuse those peers on a socket it bound itself) or `--submission-listen`.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::{Parser, ValueEnum};
use jkbase_mail::activation;
use jkbase_mail::api::{self, ApiState};
use jkbase_mail::backend::DeliveryBackend;
use jkbase_mail::backend::capture::CaptureBackend;
use jkbase_mail::backend::ses::{SesBackend, load_credentials};
use jkbase_mail::events::{Poller, SqsQueue};
use jkbase_mail::inbound::mx::{self, MxOptions};
use jkbase_mail::inbound::policy::UdsInboundPolicy;
use jkbase_mail::marketing::MarketingClient;
use jkbase_mail::marketing::confirm::ConfirmWorker;
use jkbase_mail::marketing::pages::{self, PagesState, forward_resubscribes};
use jkbase_mail::notices::NoticeWorker;
use jkbase_mail::policy::{PolicyClient, UdsPolicyClient};
use jkbase_mail::sns::{HttpsCertFetcher, SnsConfig, SnsVerifier};
use jkbase_mail::spool::Spool;
use jkbase_mail::spool_budget::SpoolBudget;
use jkbase_mail::submission::{self, SubmissionOptions};
use jkbase_mail::worker::Worker;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BackendKind {
    Ses,
    Capture,
}

#[derive(Parser, Debug)]
#[command(name = "jkbase-mail", about = "jkbase managed-mail edge")]
struct Args {
    /// Loopback address for the HTTP API (the proxy forwards `mail.{domain}` here).
    #[arg(long)]
    listen: SocketAddr,
    /// jkbase-server's mail-edge Unix socket.
    #[arg(long)]
    policy_socket: PathBuf,
    /// Durable spool directory (envelopes + bodies).
    #[arg(long)]
    spool_dir: PathBuf,
    #[arg(long, value_enum, default_value = "ses")]
    backend: BackendKind,
    /// Where `--backend capture` writes messages.
    #[arg(long)]
    capture_dir: Option<PathBuf>,
    /// 0600 env-style file: AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY. The key may send mail and
    /// receive, delete and defer messages on the event queue, nothing else.
    #[arg(long)]
    ses_credentials_file: Option<PathBuf>,
    /// SES, SNS and SQS region (D12).
    #[arg(long, default_value = "ca-central-1")]
    ses_region: String,
    /// The SQS queue SES events arrive on (`https://sqs.<region>.amazonaws.com/<account>/<name>`).
    /// Needs `--sns-topic-arn` and `--ses-credentials-file`. Without it, events aren't read.
    #[arg(long, requires = "sns_topic_arn")]
    sqs_queue_url: Option<String>,
    /// The one SNS topic whose events are accepted (P0-MAIL-9).
    #[arg(long, requires = "sqs_queue_url")]
    sns_topic_arn: Option<String>,
    /// Both spools together (inbound and outbound) may hold this much; past it, sends get `503`
    /// and SMTP `452`.
    #[arg(long, default_value_t = 4096)]
    spool_max_mib: u64,
    /// Run the inbound MX as `mx.{domain}` (this name). Without it there is no SMTP.
    #[arg(long)]
    smtp_hostname: Option<String>,
    /// Bind `:25` here instead of taking systemd's socket (development and tests).
    #[arg(long, requires = "smtp_hostname")]
    smtp_listen: Option<SocketAddr>,
    #[arg(long, default_value_t = 500)]
    smtp_max_connections: usize,
    /// Sessions from one address at once (IPv6 by /64).
    #[arg(long, default_value_t = 10)]
    smtp_per_ip: usize,
    /// Message bytes all SMTP sessions may hold in memory together.
    #[arg(long, default_value_t = 384)]
    smtp_memory_mib: usize,
    /// On stop, a session inside DATA gets this long to finish before `421`.
    #[arg(long, default_value_t = 20)]
    smtp_drain_grace_secs: u64,
    /// An ARC sealer (`d=`) whose passing chain overrides a DMARC reject. Repeatable.
    #[arg(long)]
    arc_trusted_sealer: Vec<String>,
    /// A DNS resolver for SPF/DKIM/DMARC. Repeatable; none: the system's.
    #[arg(long)]
    dns_server: Vec<IpAddr>,
    /// Take SMTP submission from tenant VMs, as this name (banner and EHLO). Without it there is
    /// no submission listener.
    #[arg(long)]
    submission_hostname: Option<String>,
    /// Bind submission here instead of taking systemd's socket (development and tests).
    #[arg(long, requires = "submission_hostname")]
    submission_listen: Option<SocketAddr>,
    #[arg(long, default_value_t = 512)]
    submission_max_connections: usize,
    /// Sessions from one VM address at once.
    #[arg(long, default_value_t = 8)]
    submission_per_vm: usize,
    /// Sessions of one tenant at once, from all its VMs (a sixteenth of the default maximum).
    #[arg(long, default_value_t = 32)]
    submission_per_tenant: usize,
    /// On stop, a session inside DATA gets this long to finish before `421`.
    #[arg(long, default_value_t = 20)]
    submission_drain_grace_secs: u64,
}

/// How long a stopping poller may take to finish the message it's reporting.
const POLLER_STOP_GRACE: Duration = Duration::from_secs(10);
/// How long the delivery worker gets, from the stop signal, to finish the copies in hand. Within the
/// unit's `TimeoutStopSec`; a submission slower than this is cut off.
const WORKER_STOP_GRACE: Duration = Duration::from_secs(30);

fn main() -> anyhow::Result<()> {
    if jkbase_common::needs::answered_capabilities(jkbase_common::needs::EDGE_CAPABILITIES) {
        return Ok(());
    }
    // Before any thread exists: it reads and clears the LISTEN_* environment.
    activation::init();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building the runtime")?
        .block_on(run())
}

async fn run() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    if !args.listen.ip().is_loopback() {
        bail!("--listen must be a loopback address: TLS and routing are the proxy's");
    }
    let smtp_slots = if args.smtp_hostname.is_some() {
        args.smtp_max_connections as u64
    } else {
        0
    };
    let submission_slots = if args.submission_hostname.is_some() {
        args.submission_max_connections as u64
    } else {
        0
    };
    let open_files = api::check_open_files_for(smtp_slots + submission_slots)?;
    // A socket systemd hands us must be served: one nobody accepts on queues its clients until
    // they give up, which looks like a hung mail server to them and like nothing at all here.
    if activation::activated() {
        for (name, flag, on) in [
            ("mail-smtp", "--smtp-hostname", args.smtp_hostname.is_some()),
            (
                "mail-submission",
                "--submission-hostname",
                args.submission_hostname.is_some(),
            ),
        ] {
            if !on && activation::take_listener(name).is_some() {
                bail!(
                    "systemd passed the `{name}` socket but {flag} is not set: serve it or drop it"
                );
            }
        }
    }
    let smtp_listener = match &args.smtp_hostname {
        None => None,
        Some(_) => Some(
            listener(
                "mail-smtp",
                "jkbase-mail-smtp.socket",
                "--smtp",
                args.smtp_listen,
            )
            .await?,
        ),
    };
    let submission_listener = match &args.submission_hostname {
        None => None,
        Some(_) => Some(
            listener(
                "mail-submission",
                "jkbase-mail-submission.socket",
                "--submission",
                args.submission_listen,
            )
            .await?,
        ),
    };

    let backend: Arc<dyn DeliveryBackend> = match args.backend {
        BackendKind::Ses => {
            let path = args
                .ses_credentials_file
                .as_deref()
                .context("--backend ses needs --ses-credentials-file")?;
            Arc::new(SesBackend::new(load_credentials(path)?, &args.ses_region))
        }
        BackendKind::Capture => {
            let dir = args
                .capture_dir
                .clone()
                .context("--backend capture needs --capture-dir")?;
            Arc::new(CaptureBackend::new(dir).context("creating --capture-dir")?)
        }
    };
    let budget = SpoolBudget::new(args.spool_max_mib.saturating_mul(1 << 20));
    let spool = Arc::new(Spool::open_with_budget(&args.spool_dir, budget.clone()).await?);
    let policy = Arc::new(UdsPolicyClient::new(&args.policy_socket));
    let poller = match (&args.sqs_queue_url, &args.sns_topic_arn) {
        (Some(url), Some(arn)) => {
            let path = args
                .ses_credentials_file
                .as_deref()
                .context("--sqs-queue-url needs --ses-credentials-file")?;
            let queue = SqsQueue::new(load_credentials(path)?, &args.ses_region, url)?;
            let sns = SnsVerifier::new(
                SnsConfig {
                    region: args.ses_region.clone(),
                    topic_arn: arn.clone(),
                },
                Arc::new(HttpsCertFetcher::new()?),
            )?
            // Beside the spool's own files (bodies/, envelopes.redb): the one writable path.
            .with_cert_file(&args.spool_dir.join("sns-certs.json"));
            let policy: Arc<dyn PolicyClient> = policy.clone();
            Some(Poller::new(Arc::new(queue), Arc::new(sns), policy))
        }
        _ => {
            tracing::warn!("no --sqs-queue-url: SES events are not read");
            None
        }
    };
    let marketing: Arc<dyn MarketingClient> = policy.clone();
    let (pages, resubs) = PagesState::new(marketing.clone());
    let confirms = ConfirmWorker::new(marketing.clone(), backend.clone());
    let notices = NoticeWorker::new(policy.clone(), backend.clone());
    let worker = Worker::new(spool.clone(), policy.clone(), backend.clone());
    let letters = Worker::letters(spool.clone(), policy.clone(), backend);
    let state = Arc::new(
        ApiState::new(policy, spool, worker.wake_handle()).with_letters(letters.wake_handle()),
    );
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!(listen = %args.listen, backend = ?args.backend, open_files, "jkbase-mail up");

    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let mut mx = match (smtp_listener, &args.smtp_hostname) {
        (Some(l), Some(hostname)) => {
            let opts = MxOptions {
                hostname: hostname.clone(),
                // Beside the outbound spool's files, in the one writable tree.
                spool_dir: args.spool_dir.join("inbound"),
                max_connections: args.smtp_max_connections,
                per_ip: args.smtp_per_ip,
                memory_bytes: args.smtp_memory_mib.saturating_mul(1 << 20),
                drain_grace: Duration::from_secs(args.smtp_drain_grace_secs),
                trusted_sealers: args.arc_trusted_sealer.clone(),
                dns_servers: args.dns_server.clone(),
            };
            let policy = Arc::new(UdsInboundPolicy::new(&args.policy_socket));
            Some(tokio::spawn(mx::run(l, opts, policy, budget, stop.clone())))
        }
        _ => None,
    };
    let mut submission = match (submission_listener, &args.submission_hostname) {
        (Some(l), Some(hostname)) => {
            let opts = SubmissionOptions {
                hostname: hostname.clone(),
                max_connections: args.submission_max_connections,
                per_vm: args.submission_per_vm,
                per_tenant: args.submission_per_tenant,
                drain_grace: Duration::from_secs(args.submission_drain_grace_secs),
            };
            Some(tokio::spawn(submission::run(
                l,
                opts,
                state.clone(),
                stop.clone(),
            )))
        }
        _ => None,
    };
    let mut events = poller.map(|p| tokio::spawn(p.run(stop)));
    // Either stops only when told to.
    let mut delivering = {
        let (worker, letters) = (worker.clone(), letters.clone());
        tokio::spawn(async move { tokio::join!(worker.run(), letters.run()) })
    };
    // Both end only with the process; neither holds anything a restart loses (the server keeps
    // the queue and the leases).
    tokio::spawn(forward_resubscribes(marketing, resubs));
    tokio::spawn(confirms.run());
    tokio::spawn(notices.run());
    let app = api::router(state).merge(pages::router(pages));
    let events_ended = async {
        match events.as_mut() {
            Some(h) => h.await,
            None => std::future::pending().await,
        }
    };
    let mx_ended = async {
        match mx.as_mut() {
            Some(h) => h.await,
            None => std::future::pending().await,
        }
    };
    let submission_ended = async {
        match submission.as_mut() {
            Some(h) => h.await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        r = api::serve(listener, app) => r.context("mail api")?,
        r = mx_ended => {
            r.context("mx")??;
            bail!("mx stopped");
        }
        r = submission_ended => {
            r.context("submission")?;
            bail!("submission stopped");
        }
        r = &mut delivering => {
            r.context("mail worker")?;
            bail!("mail worker stopped");
        }
        r = events_ended => {
            r.context("SES event poller")?;
            bail!("SES event poller stopped");
        }
        _ = shutdown() => tracing::info!("jkbase-mail stopping"),
    }
    // Let the poller finish the message it's on; anything unfinished comes back from the queue.
    // SMTP sessions drain: idle ones get `421` now, ones inside DATA get the grace first.
    // The worker finishes the copies in hand: cut off after the provider's accept but before the
    // envelope records it, one would be sent twice.
    let _ = stop_tx.send(true);
    worker.stop();
    letters.stop();
    let worker_deadline = tokio::time::Instant::now() + WORKER_STOP_GRACE;
    if let Some(h) = mx {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "mx stopped with an error"),
            Err(e) => tracing::warn!(error = %e, "mx task failed"),
        }
    }
    if let Some(h) = submission
        && let Err(e) = h.await
    {
        tracing::warn!(error = %e, "submission task failed");
    }
    if let Some(h) = events
        && tokio::time::timeout(POLLER_STOP_GRACE, h).await.is_err()
    {
        tracing::warn!("SES event poller didn't stop in time");
    }
    match tokio::time::timeout_at(worker_deadline, delivering).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(error = %e, "mail worker failed while stopping"),
        Err(_) => {
            tracing::warn!("mail worker didn't stop in time; a copy in hand may be sent twice")
        }
    }
    Ok(())
}

/// SIGTERM or Ctrl-C. Nothing is lost by stopping: anything answered `202` is in the spool, and a
/// half-done delivery resumes from its envelope.
async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

/// An SMTP port: systemd's socket `name` when socket-activated (it must then be there: binding our
/// own would fail on the port systemd holds, or worse, succeed on a stale one), else `listen`.
async fn listener(
    name: &str,
    unit: &str,
    flag: &str,
    listen: Option<SocketAddr>,
) -> anyhow::Result<tokio::net::TcpListener> {
    if activation::activated() {
        let l = activation::take_listener(name)
            .with_context(|| format!("socket-activated without the `{name}` socket ({unit})"))?;
        return Ok(tokio::net::TcpListener::from_std(l)?);
    }
    let addr = listen.with_context(|| {
        format!("{flag}-hostname needs {flag}-listen when not socket-activated")
    })?;
    tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))
}
