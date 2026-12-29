//! On-disk cert cache: confined cache paths, mtime-based renewal age, PEM → rustls key.

use anyhow::{Context, Result};
use jkbase_common::routing::WILDCARD_PREFIX;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_rustls::rustls::client::verify_server_name;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::rustls::sign::CertifiedKey;

/// Renew a cert once it's within this window of (assumed 90-day) expiry. We track
/// age by file mtime rather than parsing the cert — simple and good enough.
const RENEW_AFTER: Duration = Duration::from_secs(60 * 24 * 60 * 60); // 60 days
/// The same assumed lifetime: past it, a loaded cert no longer serves validly.
pub(super) const ASSUMED_CERT_LIFETIME: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// On-disk cache dir for a per-host (`custom/<host>`) or wildcard (`wildcard/<base>`)
/// cert. `None` for anything that isn't a plain LDH name — the name becomes a path we
/// write and `remove_dir_all`, so it must never be able to climb out of `cert_dir`
/// (control validates names too; this is the last line).
pub(super) fn cert_cache_dir(cert_dir: &Path, host: &str) -> Option<PathBuf> {
    let (sub, name) = match host.strip_prefix(WILDCARD_PREFIX) {
        Some(base) => ("wildcard", base),
        None => ("custom", host),
    };
    let safe = !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.');
    safe.then(|| cert_dir.join(sub).join(name))
}

pub(super) fn needs_renewal(cert_path: &Path) -> bool {
    older_than(cert_path, RENEW_AFTER)
}

pub(super) fn is_expired(cert_path: &Path) -> bool {
    older_than(cert_path, ASSUMED_CERT_LIFETIME)
}

/// Also when there is none.
fn older_than(cert_path: &Path, limit: Duration) -> bool {
    let modified = std::fs::metadata(cert_path).and_then(|meta| meta.modified());
    let age = modified.ok().and_then(|at| at.elapsed().ok());
    age.is_none_or(|age| age > limit)
}

pub(super) fn read_certified_key(cert_path: &Path, key_path: &Path) -> Result<CertifiedKey> {
    let cert_pem =
        std::fs::read(cert_path).with_context(|| format!("read {}", cert_path.display()))?;
    let key_pem =
        std::fs::read(key_path).with_context(|| format!("read {}", key_path.display()))?;
    certified_key_from_pem(&cert_pem, &key_pem)
}

pub(super) fn certified_key_from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<CertifiedKey> {
    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut &cert_pem[..]).collect::<std::result::Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        anyhow::bail!("no certificates in PEM");
    }
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut &key_pem[..])?
        .ok_or_else(|| anyhow::anyhow!("no private key in PEM"))?;
    let provider = CryptoProvider::get_default()
        .ok_or_else(|| anyhow::anyhow!("no rustls crypto provider installed"))?;
    CertifiedKey::from_der(certs, key, provider).context("invalid cert/key pair")
}

/// Whether `ck` is good for the names one label below `zone`. Not known, so taken to be, for a
/// `zone` of one label (`localhost`): the check refuses its wildcards, which no public CA issues.
pub(super) fn covers_names_below(ck: &CertifiedKey, zone: &str) -> bool {
    if !zone.contains('.') {
        return true;
    }
    covers(ck, &format!("any.{zone}"))
}

pub(super) fn covers(ck: &CertifiedKey, name: &str) -> bool {
    let name = ServerName::try_from(name.to_string());
    let cert = ck.end_entity_cert().and_then(ParsedCertificate::try_from);
    matches!((cert, name), (Ok(cert), Ok(name)) if verify_server_name(&cert, &name).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_cache_dir_is_confined_to_the_cert_dir() {
        let root = Path::new("/var/jkbase/certs");
        assert_eq!(
            cert_cache_dir(root, "*.play.develup.win").unwrap(),
            root.join("wildcard").join("play.develup.win")
        );
        assert_eq!(
            cert_cache_dir(root, "docs.example.com").unwrap(),
            root.join("custom").join("docs.example.com")
        );
        for bad in [
            "",
            "..",
            "../etc",
            "a/../../b",
            "*.",
            "*..x",
            "a/b",
            "*.*.x.com",
            ".x",
        ] {
            assert!(cert_cache_dir(root, bad).is_none(), "{bad:?}");
        }
    }
}
