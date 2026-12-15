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
    if let Some(suffix) = &args.mail_dns_suffix {
        return MailSettings::new(suffix, &args.mail_ses_region);
    }
    match MailSettings::new(&format!("m.{}", args.domain), &args.mail_ses_region) {
        Ok(s) => Ok(s),
        // A bare dev domain (`--domain localhost`) has no usable `m.` suffix. Without mail DNS
        // configured that only affects the records mail commands print, so boot as before.
        Err(e) if args.mail_dns_zone_id.is_none() && args.mail_dns_token_file.is_none() => {
            tracing::warn!(error = %e, domain = %args.domain,
                "managed mail: no usable default DNS suffix; set --mail-dns-suffix to use mail");
            MailSettings::new("m.jkbase.app", &args.mail_ses_region)
        }
        Err(e) => Err(e),
    }
}

/// Build the Cloudflare provider when both the zone id and the token file are configured. One
/// without the other, or an unreadable token file, is a local misconfiguration and fails boot
/// rather than silently publishing nothing; nothing here touches the network.
fn provider(args: &Args, settings: &MailSettings) -> anyhow::Result<Option<Arc<dyn DnsProvider>>> {
    let (zone, token_file) = match (&args.mail_dns_zone_id, &args.mail_dns_token_file) {
        (None, None) => return Ok(None),
        (Some(z), Some(f)) => (z.clone(), f.clone()),
        _ => anyhow::bail!("--mail-dns-zone-id and --mail-dns-token-file must be set together"),
    };
    let token = std::fs::read_to_string(&token_file)
        .map_err(|e| anyhow::anyhow!("reading mail DNS token file {}: {e}", token_file.display()))?
        .trim()
        .to_string();
    // The zone itself is checked by the reconciler (`DnsProvider::preflight`), retried with
    // backoff: a Cloudflare outage or a revoked token must never keep the server from booting.
    let dns = CloudflareDns::new(token, zone, settings.guard.clone())?;
    tracing::info!(suffix = %settings.guard.suffix(), "mail DNS reconciler: Cloudflare provider configured");
    Ok(Some(Arc::new(dns)))
}

/// Spawn the reconciler. Without a provider it still garbage-collects and retires keys.
pub(crate) fn spawn_reconciler(args: &Args, state: &Arc<AppState>) -> anyhow::Result<()> {
    let provider = provider(args, &state.mail)?;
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
