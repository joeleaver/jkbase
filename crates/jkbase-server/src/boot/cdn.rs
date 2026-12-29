//! The CDN (docs/cdn-operations.md): off unless a provider key file is given.

use super::supervise::spawn_supervised;
use crate::cdn_files::origin::{Gate, count};
use crate::cdn_files::{CdnFiles, Cloudflare, Names};
use crate::cli::Args;
use crate::secret_file::read_secret;
use anyhow::{Context, bail, ensure};
use jkbase_cdn::Secret;
use jkbase_cdn::bunny::Bunny;
use jkbase_common::served_deployment::ServedDeployments;
use jkbase_control::cdn::{Cdn, purge_loop};
use jkbase_control::store::{CDN_ORIGIN_LABEL, CdnHold, Store};
use jkbase_proxy::files::{FilesAddress, PublicFiles};
use jkbase_proxy::tls::CertManager;
use std::sync::Arc;
use std::time::Duration;

/// The CDN, and what it is asked about each fetch.
pub(crate) struct Prepared {
    pub(crate) cdn: Arc<Cdn>,
    origin_host: String,
    gate: Arc<Gate>,
}

/// What the flags say, found to fit together.
struct Settings {
    provider: Bunny,
    origin_host: String,
    records: Cloudflare,
    names: Names,
}

/// The CDN if it is configured. The provider or DNS being down doesn't fail boot, as nothing here asks them.
pub(crate) fn prepare(
    args: &Args,
    store: &Store,
    certs: Option<&Arc<CertManager>>,
) -> anyhow::Result<Option<Prepared>> {
    let Some(set) = settings(args, store)? else {
        return Ok(None);
    };
    let certs = certs.context("the CDN needs --tls")?.clone();
    let files = CdnFiles::new(
        set.names,
        Arc::new(set.records),
        certs,
        Arc::new(|name, rtype| Box::pin(jkbase_control::api::doh_lookup(name, rtype))),
    );
    let cdn = Cdn::new(
        store.clone(),
        Arc::new(set.provider),
        Arc::new(files),
        set.origin_host.clone(),
    );
    Ok(Some(Prepared {
        cdn: Arc::new(cdn),
        origin_host: set.origin_host,
        gate: Gate::new(store.clone()),
    }))
}

/// One flag without what it needs, or a key file others can read, fails boot.
fn settings(args: &Args, store: &Store) -> anyhow::Result<Option<Settings>> {
    let (file, origin) = match (&args.cdn_key_file, &args.cdn_origin_host) {
        (None, None) => {
            let used = |r: &jkbase_control::store::CdnZoneRow| {
                use jkbase_control::store::CdnZoneState::{Assigned, Retiring};
                matches!(r.state, Assigned(_) | Retiring(_))
            };
            let zones = store.cdn_zones()?;
            let n = zones.iter().filter(|r| used(r)).count();
            if n > 0 {
                tracing::error!(
                    zones = n,
                    "cdn: zones are in use and no --cdn-key-file is given: \
                    nobody watches what they spend, only their caps hold"
                );
            }
            if !zones.is_empty() && matches!(store.cdn_hold()?, CdnHold::Restored { .. }) {
                tracing::error!(
                    "cdn: ALARM: the CDN is held after a restore and no --cdn-key-file is given: \
                    zones that are free by the copy may be in use too (docs/cdn-operations.md)"
                );
            }
            return Ok(None);
        }
        (Some(f), Some(o)) => (f, o.trim().to_ascii_lowercase()),
        _ => anyhow::bail!("--cdn-key-file and --cdn-origin-host must be set together"),
    };
    // One label below the domain, so its wildcard certificate is good for it; that very label, as no
    // project can have it.
    let domain = args.domain.to_ascii_lowercase();
    let only = format!("{CDN_ORIGIN_LABEL}.{domain}");
    ensure!(origin == only, "--cdn-origin-host must be {only}");
    let taken = store.get_project(CDN_ORIGIN_LABEL)?.is_some()
        || store.get_domain(CDN_ORIGIN_LABEL)?.is_some()
        || store.get_domain(&only)?.is_some();
    ensure!(!taken, "{only} is a project's: it has to give it up first");
    ensure!(
        args.files_address,
        "the CDN serves the files address: set --files-address too, or take the --cdn- settings away"
    );
    ensure!(args.tls, "the CDN needs --tls: it fetches over HTTPS");
    ensure!(
        args.acme_dns_provider == "cloudflare",
        "the CDN needs ACME_DNS_PROVIDER=cloudflare: it changes DNS records, \
         and must see first who made the ones that are there"
    );
    let (Some(token), Some(zone)) = (&args.cloudflare_token, &args.cloudflare_zone_id) else {
        bail!("the CDN needs --cloudflare-token-file and --cloudflare-zone-id, to change DNS");
    };
    let names = Names::new(&domain);
    let records = Cloudflare::new(token.expose(), zone, names.clone())?;
    let key = read_secret(file, "CDN provider key file")?;
    let provider = Bunny::new(Secret::new(key.expose()))?;
    tracing::info!(%origin, "cdn: configured");
    Ok(Some(Settings {
        provider,
        origin_host: origin,
        records,
        names,
    }))
}

/// Have the files address answer the CDN too. An error if it couldn't start: zones would be left
/// without an origin.
pub(crate) fn join(
    cdn: &Prepared,
    address: Option<FilesAddress>,
    files: Arc<dyn PublicFiles>,
    served: ServedDeployments,
) -> anyhow::Result<FilesAddress> {
    let address = address.context("the CDN is on, and the files address couldn't start")?;
    let joined = address.with_cdn(&cdn.origin_host, cdn.gate.clone(), files, served);
    joined.context("answering the CDN")
}

/// Watch the zones, send out purges, and keep and count what origin answers them.
pub(crate) fn spawn(prepared: &Prepared, files: FilesAddress, store: Store, poll_secs: u64) {
    let every = Duration::from_secs(poll_secs);
    let c = prepared.cdn.clone();
    spawn_supervised("cdn zones", move || c.clone().run(every));
    let c = prepared.cdn.clone();
    spawn_supervised("cdn purges", move || purge_loop(c.clone()));
    let (c, gate) = (prepared.cdn.clone(), prepared.gate.clone());
    spawn_supervised("cdn origin", move || gate.clone().keep_fresh(c.clone()));
    spawn_supervised("cdn origin bytes", move || {
        count(files.clone(), store.clone())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn it_is_off_unless_wholly_configured() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.redb")).unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "test-key\n").unwrap();
        let mode = |m| std::fs::set_permissions(&key, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o600);
        let prep = |more: &[&str]| {
            let base = ["jkbase-server", "--fc-dir", "/fc", "--agent-bin", "/agent"];
            let mut args = Args::try_parse_from(base.iter().chain(more)).unwrap();
            args.domain = "example.com".into();
            args.cloudflare_token = Some(crate::secret_file::Secret::new("test-token".into()));
            settings(&args, &store).map(|c| c.is_some())
        };
        let file = ["--cdn-key-file", key.to_str().unwrap()];
        let origin = ["--cdn-origin-host", "cdn-origin.example.com"];
        let rest = ["--files-address", "--tls", "--cloudflare-zone-id", "z1"];
        assert!(!prep(&[]).unwrap());
        assert!(prep(&file).is_err());
        assert!(prep(&origin).is_err());
        let with = |rest: &[&str]| prep(&[&file[..], &origin[..], rest].concat());
        assert!(with(&rest).unwrap());
        // Not without the files address, TLS or DNS.
        for left_out in [&rest[1..], &["--files-address"], &rest[..2]] {
            assert!(with(left_out).is_err(), "{left_out:?}");
        }
        assert!(
            prep(&[&file[..], &["--cdn-origin-host", "x.example.com"], &rest].concat()).is_err()
        );
        mode(0o640);
        let e = with(&rest).unwrap_err();
        assert!(!format!("{e:#}").contains("test-key"));
        mode(0o600);
        std::fs::write(&key, "two\nlines").unwrap();
        assert!(with(&rest).is_err());
    }
}
