//! Managed mail (M1): the server's mail settings and the DNS reconciler for jkbase's own records
//! under `m.{domain}` (docs/managed-mail-design.md §4(c), D7).

use crate::cli::Args;
use crate::mail_dns_cloudflare::CloudflareDns;
use jkbase_control::api::AppState;
use jkbase_control::mail::dns::DnsProvider;
use jkbase_control::mail::reconcile::{MailSettings, reconcile_loop};
use std::sync::Arc;

/// Mail settings from the flags: the record suffix (default `m.{domain}`) and the SES region.
pub(crate) fn settings(args: &Args) -> anyhow::Result<MailSettings> {
    let suffix = args
        .mail_dns_suffix
        .clone()
        .unwrap_or_else(|| format!("m.{}", args.domain));
    MailSettings::new(&suffix, &args.mail_ses_region)
}

/// Build the Cloudflare provider when both the zone id and the token file are configured. One
/// without the other is a misconfiguration and fails boot rather than silently publishing nothing.
async fn provider(args: &Args, settings: &MailSettings) -> anyhow::Result<Option<Arc<dyn DnsProvider>>> {
    let (zone, token_file) = match (&args.mail_dns_zone_id, &args.mail_dns_token_file) {
        (None, None) => return Ok(None),
        (Some(z), Some(f)) => (z.clone(), f.clone()),
        _ => anyhow::bail!("--mail-dns-zone-id and --mail-dns-token-file must be set together"),
    };
    let token = std::fs::read_to_string(&token_file)
        .map_err(|e| anyhow::anyhow!("reading mail DNS token file {}: {e}", token_file.display()))?
        .trim()
        .to_string();
    let dns = CloudflareDns::new(token, zone, settings.guard.clone())?;
    let zone_name = dns.verify_zone().await?;
    tracing::info!(zone = %zone_name, suffix = %settings.guard.suffix(), "mail DNS reconciler: Cloudflare provider ready");
    Ok(Some(Arc::new(dns)))
}

/// Spawn the reconciler. Without a provider it still garbage-collects and retires keys.
pub(crate) async fn spawn_reconciler(args: &Args, state: &Arc<AppState>) -> anyhow::Result<()> {
    let provider = provider(args, &state.mail).await?;
    if provider.is_none() {
        tracing::info!("mail DNS reconciler: no provider configured; mail records are not published");
    }
    tokio::spawn(reconcile_loop(
        state.store.clone(),
        provider,
        state.dns_lookup.clone(),
        state.mail.clone(),
    ));
    Ok(())
}
