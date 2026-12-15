//! `jkbase-mail`: the managed-mail edge process (docs/managed-mail-design.md §3). Serves the send
//! API and provider-event intake on loopback (behind `jkbase-proxy`, which terminates TLS for
//! `mail.{domain}`) and runs the delivery worker over the durable spool. Every policy decision is
//! asked of `jkbase-server` over `--policy-socket`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, bail};
use clap::{Parser, ValueEnum};
use jkbase_mail::api::{self, ApiState};
use jkbase_mail::backend::DeliveryBackend;
use jkbase_mail::backend::capture::CaptureBackend;
use jkbase_mail::backend::ses::{SesBackend, load_credentials};
use jkbase_mail::policy::UdsPolicyClient;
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
    /// 0600 env-style file: AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY (send-only key).
    #[arg(long)]
    ses_credentials_file: Option<PathBuf>,
    /// SES and SNS region (D12).
    #[arg(long, default_value = "ca-central-1")]
    ses_region: String,
    /// The one SNS topic whose events are accepted (P0-MAIL-9). Without it, `/_provider/ses`
    /// answers 404.
    #[arg(long)]
    sns_topic_arn: Option<String>,
}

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
    let sns = match &args.sns_topic_arn {
        Some(arn) => Some(Arc::new(
            SnsVerifier::new(
                SnsConfig {
                    region: args.ses_region.clone(),
                    topic_arn: arn.clone(),
                },
                Arc::new(HttpsCertFetcher::new()?),
            )?
            // Beside the spool's own files (bodies/, envelopes.redb): the one writable path.
            .with_cert_file(&args.spool_dir.join("sns-certs.json")),
        )),
        None => {
            tracing::warn!("no --sns-topic-arn: provider events are not accepted");
            None
        }
    };

    let spool = Arc::new(Spool::open(&args.spool_dir).await?);
    let policy = Arc::new(UdsPolicyClient::new(&args.policy_socket));
    let worker = Worker::new(spool.clone(), policy.clone(), backend);
    let state = Arc::new(ApiState::new(policy, spool, sns, worker.wake_handle())?);
    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    tracing::info!(listen = %args.listen, backend = ?args.backend, "jkbase-mail up");

    let worker = tokio::spawn(worker.run());
    tokio::select! {
        r = api::serve(listener, api::router(state)) => r.context("mail api")?,
        r = worker => r.context("mail worker")?,
        _ = shutdown() => tracing::info!("jkbase-mail stopping"),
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
