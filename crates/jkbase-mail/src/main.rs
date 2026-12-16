//! `jkbase-mail`: the managed-mail edge process (docs/managed-mail-design.md §3). Serves the send
//! API on loopback (behind `jkbase-proxy`, which terminates TLS for `mail.{domain}`), runs the
//! delivery worker over the durable spool, and pulls SES events from its SQS queue. Every policy
//! decision is asked of `jkbase-server` over `--policy-socket`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use clap::{Parser, ValueEnum};
use jkbase_mail::api::{self, ApiState};
use jkbase_mail::backend::DeliveryBackend;
use jkbase_mail::backend::capture::CaptureBackend;
use jkbase_mail::backend::ses::{SesBackend, load_credentials};
use jkbase_mail::events::{Poller, SqsQueue};
use jkbase_mail::marketing::MarketingClient;
use jkbase_mail::marketing::confirm::ConfirmWorker;
use jkbase_mail::marketing::pages::{self, PagesState, forward_resubscribes};
use jkbase_mail::policy::{PolicyClient, UdsPolicyClient};
use jkbase_mail::sns::{HttpsCertFetcher, SnsConfig, SnsVerifier};
use jkbase_mail::spool::Spool;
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
}

/// How long a stopping poller may take to finish the message it's reporting.
const POLLER_STOP_GRACE: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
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
    let open_files = api::check_open_files()?;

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
    let spool = Arc::new(Spool::open(&args.spool_dir).await?);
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
    let worker = Worker::new(spool.clone(), policy.clone(), backend);
    let state = Arc::new(ApiState::new(policy, spool, worker.wake_handle()));
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!(listen = %args.listen, backend = ?args.backend, open_files, "jkbase-mail up");

    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let mut events = poller.map(|p| tokio::spawn(p.run(stop)));
    let worker = tokio::spawn(worker.run());
    // Both end only with the process; neither holds anything a restart loses (the server keeps
    // the queue and the leases).
    tokio::spawn(forward_resubscribes(marketing, resubs));
    tokio::spawn(confirms.run());
    let app = api::router(state).merge(pages::router(pages));
    let events_ended = async {
        match events.as_mut() {
            Some(h) => h.await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        r = api::serve(listener, app) => r.context("mail api")?,
        r = worker => r.context("mail worker")?,
        r = events_ended => {
            r.context("SES event poller")?;
            bail!("SES event poller stopped");
        }
        _ = shutdown() => tracing::info!("jkbase-mail stopping"),
    }
    // Let the poller finish the message it's on; anything unfinished comes back from the queue.
    let _ = stop_tx.send(true);
    if let Some(h) = events
        && tokio::time::timeout(POLLER_STOP_GRACE, h).await.is_err()
    {
        tracing::warn!("SES event poller didn't stop in time");
    }
    Ok(())
}

/// SIGTERM or Ctrl-C. Stopping mid-flight is safe: anything answered `202` is in the spool, and a
/// half-done delivery resumes from its envelope.
async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
