//! STARTTLS material for `mx.{domain}`. The server hands the edge the certificate and key it
//! issued for that one name (`/v1/mx-tls`): the edge never holds the platform wildcard's key, so
//! a compromised edge can't impersonate any other `*.{domain}` host. Until there is one, STARTTLS
//! isn't offered (sending MTAs then deliver in the clear, as opportunistic TLS allows).

use std::sync::{Arc, RwLock};

use anyhow::{Context as _, bail};
use rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

#[derive(Default)]
pub struct TlsSource {
    cfg: RwLock<Option<Arc<ServerConfig>>>,
    /// The chain last installed, so a refresh that brings the same cert is a no-op.
    installed: RwLock<Option<String>>,
}

impl TlsSource {
    pub fn new() -> Arc<TlsSource> {
        Arc::new(TlsSource::default())
    }

    pub fn available(&self) -> bool {
        self.cfg.read().unwrap().is_some()
    }

    pub fn acceptor(&self) -> Option<TlsAcceptor> {
        self.cfg.read().unwrap().clone().map(TlsAcceptor::from)
    }

    /// Install a PEM chain and key (replacing what's there); `Ok(false)` if it was already in
    /// place. A bad pair leaves the old one serving.
    pub fn install_pem(&self, chain_pem: &str, key_pem: &str) -> anyhow::Result<bool> {
        if self.installed.read().unwrap().as_deref() == Some(chain_pem) && self.available() {
            return Ok(false);
        }
        let cfg = server_config(chain_pem, key_pem)?;
        *self.cfg.write().unwrap() = Some(Arc::new(cfg));
        *self.installed.write().unwrap() = Some(chain_pem.to_string());
        Ok(true)
    }
}

/// A rustls server config on the `ring` provider, named explicitly: the AWS SDK links
/// `aws-lc-rs` too, and with two providers compiled in rustls has no process default.
pub fn server_config(chain_pem: &str, key_pem: &str) -> anyhow::Result<ServerConfig> {
    let certs: Vec<_> = rustls_pemfile::certs(&mut chain_pem.as_bytes())
        .collect::<Result<_, _>>()
        .context("reading the mx certificate chain")?;
    if certs.is_empty() {
        bail!("the mx certificate chain is empty");
    }
    let key = rustls_pemfile::private_key(&mut key_pem.as_bytes())
        .context("reading the mx key")?
        .context("no private key in the mx key PEM")?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("the mx certificate and key don't match")?;
    Ok(cfg)
}
