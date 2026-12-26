//! Managed mail: the server's mail settings, the DNS reconciler for jkbase's own records under
//! `m.{domain}` (M1, docs/managed-mail-design.md §4(c), D7), the provider provisioner (M2, §4(e)),
//! the send-ledger GC, and the mail edge's policy socket (§3, D4).

use super::supervise::spawn_supervised;
use crate::cli::Args;
use crate::mail_dns_cloudflare::CloudflareDns;
use crate::mail_ses::SesProvisioner;
use jkbase_control::api::AppState;
use jkbase_control::mail::dns::DnsProvider;
use jkbase_control::mail::edge::{EdgeState, edge_router, ledger_gc_loop};
use jkbase_control::mail::inbound::{InboundEdge, inbound_router};
use jkbase_control::mail::letter_notices::letter_notice_loop;
use jkbase_control::mail::mailbox_deliver::MailboxHost;
use jkbase_control::mail::mailbox_notices::mailbox_age_loop;
use jkbase_control::mail::edge_marketing::digest_loop;
use jkbase_control::mail::provision::{LocalProvider, MailProvider, provision_loop};
use jkbase_control::mail::reconcile::{MailSettings, reconcile_loop};
use std::sync::Arc;
use tokio::net::UnixListener;

/// Suffix used when `m.{domain}` isn't a usable name and mail DNS isn't configured: printed
/// records then point at a reserved-TLD name nobody can mistake for a real one.
const DEV_FALLBACK_SUFFIX: &str = "m.mail.invalid";

/// Mail settings from the flags: the record suffix (default `m.{domain}`), the SES region, and,
/// once one runs, jkbase's inbound MX, where the mailto unsubscribe address's MX points.
fn settings(args: &Args) -> anyhow::Result<MailSettings> {
    if args.mail_inbound_mx.as_deref().is_some_and(|m| m.trim().is_empty()) {
        anyhow::bail!("--mail-inbound-mx must name a host");
    }
    let with_mx = |s: MailSettings| match &args.mail_inbound_mx {
        Some(mx) => s.with_mx_host(mx),
        None => s,
    };
    if let Some(suffix) = &args.mail_dns_suffix {
        return Ok(with_mx(MailSettings::new(suffix, &args.mail_ses_region)?));
    }
    match MailSettings::new(&format!("m.{}", args.domain), &args.mail_ses_region) {
        Ok(s) => Ok(with_mx(s)),
        // A bare dev domain (`--domain localhost`) has no usable `m.` suffix. Without mail DNS
        // configured that only affects the records mail commands print, so boot as before.
        Err(e) if args.mail_dns_zone_id.is_none() && args.mail_dns_token_file.is_none() => {
            tracing::warn!(error = %e, domain = %args.domain,
                "managed mail: no usable default DNS suffix; set --mail-dns-suffix to use mail");
            MailSettings::new(DEV_FALLBACK_SUFFIX, &args.mail_ses_region)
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

/// The delivery provider the provisioner drives: SES when the control credentials are configured
/// (then the events topic must be too), else [`LocalProvider`], which records provisioning as
/// done so the send gate behaves the same in dev. Reads local files only.
fn mail_provider(args: &Args) -> anyhow::Result<Arc<dyn MailProvider>> {
    match (&args.mail_ses_control_credentials_file, &args.mail_ses_events_topic_arn) {
        (Some(creds), Some(topic)) => {
            let ses = SesProvisioner::from_files(creds, &args.mail_ses_region, topic)?;
            tracing::info!(region = %args.mail_ses_region, "mail provisioning: SES provider configured");
            Ok(Arc::new(ses))
        }
        (None, None) => Ok(Arc::new(LocalProvider)),
        _ => anyhow::bail!(
            "--mail-ses-control-credentials-file and --mail-ses-events-topic-arn must be set together"
        ),
    }
}

/// The edge's two sockets: the policy protocol, and submission attestation beside it
/// (`jkbase_common::mail_attest`), both behind the same uid gate.
struct EdgeSockets {
    policy: UnixListener,
    attest: std::os::unix::net::UnixListener,
    uid: u32,
}

/// The mail edge sockets, bound now (stale socket replaced, 0660, owned by the edge uid) so a bad
/// path or uid fails boot. Both flags or neither.
fn edge_socket(args: &Args) -> anyhow::Result<Option<EdgeSockets>> {
    match (&args.mail_socket, args.mail_edge_uid) {
        (Some(path), Some(uid)) => {
            let attest = jkbase_common::mail_attest::attest_socket_path(path);
            let policy = crate::mail_edge::bind(path, uid)?;
            Ok(Some(EdgeSockets { policy, attest: crate::mail_edge::bind_attest(&attest, uid)?, uid }))
        }
        (None, None) => Ok(None),
        _ => anyhow::bail!("--mail-socket and --mail-edge-uid must be set together"),
    }
}

/// `mail.{domain}` forwards to jkbase-mail's HTTP listener, which only ever listens on loopback.
pub(crate) fn edge_http_addr(args: &Args) -> anyhow::Result<Option<String>> {
    match args.mail_edge_addr {
        Some(a) if !a.ip().is_loopback() => {
            anyhow::bail!("--mail-edge-addr must be a loopback address, got {a}")
        }
        a => Ok(a.map(|a| a.to_string())),
    }
}

/// Mail settings, the DNS and delivery providers, and the edge socket, all from local
/// configuration only (no network). Called before the proxy starts serving, so a
/// misconfiguration fails boot cleanly.
pub(crate) struct MailBoot {
    pub(crate) settings: MailSettings,
    provider: Option<Arc<dyn DnsProvider>>,
    mail_provider: Arc<dyn MailProvider>,
    edge: Option<EdgeSockets>,
    /// `mail.{domain}`: the host of the unsubscribe and confirmation links (the proxy forwards it
    /// to the edge).
    web_host: String,
    /// `--mail-inbound-mx` is set: marketing mail names the mailto address.
    settings_mailto: bool,
}

pub(crate) fn prepare(args: &Args) -> anyhow::Result<MailBoot> {
    let settings = settings(args)?;
    let provider = provider(args, &settings)?;
    let mail_provider = mail_provider(args)?;
    edge_http_addr(args)?;
    let edge = edge_socket(args)?;
    let web_host = format!("mail.{}", args.domain);
    let settings_mailto = args.mail_inbound_mx.is_some();
    Ok(MailBoot { settings, provider, mail_provider, edge, web_host, settings_mailto })
}

/// Spawn the mail loops: the DNS reconciler (without a DNS provider it still garbage-collects and
/// retires keys), the provider provisioner, the ledger GC, and the edge socket server (outbound
/// policy and, M4, the inbound routes: RCPT decisions, the ledger, delivery into the app VM, and
/// the `mx.` STARTTLS cert, which only a configured edge makes the cert manager issue).
pub(crate) fn spawn(
    boot: MailBoot,
    state: &Arc<AppState>,
    planes: &super::Planes,
    data_dir: &std::path::Path,
    cert_manager: Option<Arc<jkbase_proxy::tls::CertManager>>,
    host_id: &str,
    mailbox_host: Arc<dyn MailboxHost>,
) {
    if boot.provider.is_none() {
        tracing::info!("mail DNS reconciler: no provider configured; mail records are not published");
    }
    let mail = &state.mail;
    // Supervised: a panic in a pass restarts the loop (logged loudly) instead of silently ending
    // DNS publishing, provisioning, ledger GC or the digest for the life of the process.
    let (store, provider, lookup, settings) =
        (state.store.clone(), boot.provider, state.dns_lookup.clone(), mail.clone());
    spawn_supervised("mail dns reconcile", move || {
        reconcile_loop(store.clone(), provider.clone(), lookup.clone(), settings.clone())
    });
    let notices = boot.mail_provider.clone();
    let (store, provider) = (state.store.clone(), boot.mail_provider);
    let (kick, dns_kick) = (mail.provision_kick.clone(), mail.kick.clone());
    let mailboxes = state.mailboxes;
    spawn_supervised("mail provision", move || {
        provision_loop(store.clone(), provider.clone(), mailboxes, kick.clone(), dns_kick.clone())
    });
    if state.mailboxes {
        let store = state.store.clone();
        spawn_supervised("mailbox mail that waits", move || {
            mailbox_age_loop(store.clone(), notices.clone())
        });
    }
    let store = state.store.clone();
    spawn_supervised("mail ledger gc", move || ledger_gc_loop(store.clone()));
    let store = state.store.clone();
    spawn_supervised("mail digest", move || digest_loop(store.clone()));
    // Before the edge (RCPT reads the committed copies) and the control API (a deploy decides
    // the signing secret from them) serve: no deploy is in flight (a cold-boot wake may commit
    // beside it, from the same `live`).
    crate::mail_inbound_host::recommit_all_rules(data_dir);
    match boot.edge {
        Some(EdgeSockets { policy: listener, attest, uid }) => {
            let edge = EdgeState::new(state.store.clone(), mail.guard.suffix(), mail.provision_kick.clone())
                .with_web_host(&boot.web_host)
                .with_mailto(boot.settings_mailto)
                // Gateway submissions (M3) resolve their source address among this host's VMs.
                .with_host_id(host_id)
                .with_mailboxes(state.mailboxes);
            if let Some(cm) = &cert_manager {
                cm.enable_mx_cert();
            }
            let host = crate::mail_inbound_host::ServerInboundHost {
                data_dir: data_dir.to_path_buf(),
                // The APP VM's wake seam, as HTTP routing uses (never the DB reach plane's).
                wake: crate::wake::app_wake_callback(
                    planes.platform.clone(),
                    planes.routing.clone(),
                    planes.domains.clone(),
                    planes.shipper.clone(),
                ),
                app_port: crate::mail_inbound_host::APP_PORT,
                cert_manager,
            };
            let mut inbound = InboundEdge::new(state.store.clone(), Arc::new(host), mail.guard.suffix());
            inbound.mailboxes = state.mailboxes;
            inbound.mailbox_host = Some(mailbox_host);
            let edge = Arc::new(edge);
            let inbound = Arc::new(inbound);
            if state.mailboxes {
                // Beside the mail from outside: both share the VMs' places.
                let inbound = inbound.clone();
                spawn_supervised("letter failure notices", move || letter_notice_loop(inbound.clone()));
            }
            let router = edge_router(edge.clone()).merge(inbound_router(inbound));
            tracing::info!(edge_uid = uid, "mail edge socket: serving");
            tokio::spawn(crate::mail_edge::serve(listener, uid, router, crate::mail_edge::so_peercred_uid));
            // Submission peers (M3): the accepted socket itself, read here, never an address.
            tokio::spawn(crate::mail_edge::serve_attest(attest, uid, edge));
        }
        None => tracing::info!("mail edge socket: not configured; outbound mail can't be sent"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn args(extra: &[&str]) -> Args {
        let mut argv = vec!["jkbase-server", "--fc-dir", "/x", "--agent-bin", "/y"];
        if !extra.contains(&"--domain") {
            argv.extend_from_slice(&["--domain", "jkbase.app"]);
        }
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).unwrap()
    }

    #[test]
    fn the_mailto_and_its_mx_need_an_inbound_mx() {
        let s = prepare(&args(&[])).unwrap();
        assert!(s.settings.mx_host.is_none() && !s.settings_mailto);
        let s = prepare(&args(&["--mail-inbound-mx", "mx.jkbase.app"])).unwrap();
        assert_eq!(s.settings.mx_host.as_deref(), Some("mx.jkbase.app"));
        assert!(s.settings_mailto);
        assert!(prepare(&args(&["--mail-inbound-mx", " "])).is_err());
    }

    #[test]
    fn suffix_defaults_falls_back_only_without_mail_dns() {
        let s = prepare(&args(&["--domain", "jkbase.app"])).unwrap();
        assert_eq!(s.settings.guard.suffix(), "m.jkbase.app");
        assert!(s.provider.is_none());
        // A bare dev domain still boots, with an obviously unusable suffix.
        let s = prepare(&args(&["--domain", "localhost"])).unwrap();
        assert_eq!(s.settings.guard.suffix(), DEV_FALLBACK_SUFFIX);
        // ...but not once mail DNS is configured.
        assert!(prepare(&args(&["--domain", "localhost", "--mail-dns-zone-id", "abc", "--mail-dns-token-file", "/nonexistent"])).is_err());
        assert!(prepare(&args(&["--mail-dns-zone-id", "abc"])).is_err(), "zone id without token file");
        assert!(prepare(&args(&["--mail-dns-suffix", "jkbase.app"])).is_err(), "a zone apex is never a suffix");
    }

    #[tokio::test]
    async fn mail_flags_come_in_pairs_and_stay_local() {
        // SES: credentials and topic together; a bad topic or a missing file fails boot.
        assert!(prepare(&args(&["--mail-ses-control-credentials-file", "/nonexistent"])).is_err());
        assert!(prepare(&args(&["--mail-ses-events-topic-arn", "arn:aws:sns:ca-central-1:315720995216:t"])).is_err());
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join("ses");
        std::fs::write(&creds, "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=b\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
        let c = creds.to_str().unwrap();
        assert!(prepare(&args(&["--mail-ses-control-credentials-file", c, "--mail-ses-events-topic-arn", "arn:aws:sns:ca-central-1:315720995216:t"])).is_ok());
        assert!(
            prepare(&args(&["--mail-ses-control-credentials-file", c, "--mail-ses-events-topic-arn", "arn:aws:sns:us-east-1:315720995216:t"])).is_err(),
            "topic outside the SES region"
        );
        // Edge socket: path and uid together; the edge HTTP addr is loopback only.
        assert!(prepare(&args(&["--mail-socket", "/x.sock"])).is_err());
        assert!(prepare(&args(&["--mail-edge-uid", "990"])).is_err());
        assert!(prepare(&args(&["--mail-edge-addr", "0.0.0.0:8025"])).is_err());
        let a = args(&["--mail-edge-addr", "127.0.0.1:8025"]);
        assert_eq!(edge_http_addr(&a).unwrap().as_deref(), Some("127.0.0.1:8025"));
        assert_eq!(edge_http_addr(&args(&[])).unwrap(), None);
        let none = prepare(&args(&[])).unwrap();
        assert!(none.edge.is_none());
    }
}
