//! ACME plumbing: the account, and the HTTP-01 / DNS-01 order flows that end in a
//! persisted cert.

use super::cert_files::certified_key_from_pem;
use super::{CertManager, TlsConfig};
use anyhow::{Context, Result};
use instant_acme::{
    Account, AccountCredentials, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder,
    OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, DistinguishedName, KeyPair};
use std::path::Path;
use std::time::Duration;
use tokio_rustls::rustls::sign::CertifiedKey;
use tracing::{info, warn};

/// Longest a DNS-01 order may take: each step of a good one is over within 30 s. One that hangs
/// would count as in flight, and never be made again, until a restart.
const ORDER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Longest the removal of one of its records may take.
const DELETE_TIMEOUT: Duration = Duration::from_secs(30);

impl CertManager {
    pub(super) async fn issue_http01(&self, host: &str) -> Result<CertifiedKey> {
        let mut order = self
            .account
            .new_order(&NewOrder::new(&[Identifier::Dns(host.to_string())]))
            .await
            .context("failed to create ACME order")?;

        let mut tokens: Vec<String> = Vec::new();
        {
            let mut authorizations = order.authorizations();
            while let Some(result) = authorizations.next().await {
                let mut auth = result.context("failed to get authorization")?;
                let mut challenge = auth
                    .challenge(ChallengeType::Http01)
                    .ok_or_else(|| anyhow::anyhow!("no HTTP-01 challenge offered"))?;
                let token = challenge.token.clone();
                let key_auth = challenge.key_authorization().as_str().to_string();
                self.challenges
                    .write()
                    .await
                    .insert(token.clone(), key_auth);
                tokens.push(token);
                challenge
                    .set_ready()
                    .await
                    .context("failed to mark challenge ready")?;
            }
        }

        let result = self.finalize_order(&mut order, host).await;

        // Always clean up published challenge responses.
        {
            let mut challenges = self.challenges.write().await;
            for t in &tokens {
                challenges.remove(t);
            }
        }
        result
    }

    async fn finalize_order(
        &self,
        order: &mut instant_acme::Order,
        host: &str,
    ) -> Result<CertifiedKey> {
        await_order_ready(order).await?;

        let key_pair = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![host.to_string()])?;
        params.distinguished_name = DistinguishedName::new();
        let csr = params.serialize_request(&key_pair)?;
        order
            .finalize_csr(csr.der())
            .await
            .context("failed to finalize order")?;
        let cert_chain = order
            .poll_certificate(&RetryPolicy::default())
            .await
            .context("failed to get certificate")?;
        let key_pem = key_pair.serialize_pem();

        // Persist for restart, then build the in-memory key.
        let dir = self.cfg.cert_dir.join("custom").join(host);
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(dir.join("fullchain.pem"), &cert_chain).await?;
        tokio::fs::write(dir.join("privkey.pem"), &key_pem).await?;

        certified_key_from_pem(cert_chain.as_bytes(), key_pem.as_bytes())
    }

    pub(super) async fn provision_cert(
        &self,
        identifiers: &[Identifier],
        challenge_name: &str,
        cert_path: &Path,
        key_path: &Path,
    ) -> Result<()> {
        let mut record_handles: Vec<String> = Vec::new();
        let order = self.issue_cert_order(identifiers, challenge_name, &mut record_handles);
        let outcome = tokio::time::timeout(ORDER_TIMEOUT, order).await;
        // Always remove the published challenge records — on success AND failure — so a failed
        // attempt doesn't leak `_acme-challenge` TXTs (which the RFC2136 `append` path would
        // otherwise accumulate at the same name across retries). Best-effort.
        for handle in &record_handles {
            let delete = self.cfg.dns_provider.delete_txt(handle);
            let _ = tokio::time::timeout(DELETE_TIMEOUT, delete).await;
        }
        let (cert_chain, key_pem) = outcome.context("the ACME order took too long")??;
        // Outside the timeout, which could otherwise leave a cert with another's key.
        tokio::fs::write(cert_path, &cert_chain).await?;
        tokio::fs::write(key_path, key_pem).await?;
        info!(cert = %cert_path.display(), "certificate provisioned");
        Ok(())
    }

    /// One ACME DNS-01 order flow. ALL of `identifiers` are expected to share the single
    /// DNS-01 `challenge_name` — true for the apex order (`{domain}` + `*.{domain}` both
    /// validate at `_acme-challenge.{domain}`) and trivially for the single-SAN db order.
    /// Keeping apex and db as SEPARATE orders is exactly what lets each hard-code its own
    /// challenge name instead of deriving it per authorization. Each published challenge
    /// handle is pushed into `record_handles` so [`Self::provision_cert`] always cleans up.
    /// The certificate chain and its key, PEM.
    async fn issue_cert_order(
        &self,
        identifiers: &[Identifier],
        challenge_name: &str,
        record_handles: &mut Vec<String>,
    ) -> Result<(String, String)> {
        let mut order = self
            .account
            .new_order(&NewOrder::new(identifiers))
            .await
            .context("failed to create ACME order")?;

        {
            let mut authorizations = order.authorizations();
            while let Some(result) = authorizations.next().await {
                let mut auth = result.context("failed to get authorization")?;
                let mut challenge = auth
                    .challenge(ChallengeType::Dns01)
                    .ok_or_else(|| anyhow::anyhow!("no DNS-01 challenge found"))?;
                let dns_value = challenge.key_authorization().dns_value();
                let record_id = self
                    .cfg
                    .dns_provider
                    .create_txt(challenge_name, &dns_value)
                    .await?;
                record_handles.push(record_id);
                info!("waiting for DNS propagation...");
                tokio::time::sleep(Duration::from_secs(15)).await;
                challenge
                    .set_ready()
                    .await
                    .context("failed to mark challenge ready")?;
            }
        }

        await_order_ready(&mut order).await?;
        let key_pair = KeyPair::generate()?;
        let domain_names: Vec<String> = identifiers
            .iter()
            .filter_map(|id| match id {
                Identifier::Dns(d) => Some(d.clone()),
                _ => None,
            })
            .collect();
        let mut params = CertificateParams::new(domain_names)?;
        params.distinguished_name = DistinguishedName::new();
        let csr = params.serialize_request(&key_pair)?;
        order
            .finalize_csr(csr.der())
            .await
            .context("failed to finalize order")?;
        let cert_chain = order
            .poll_certificate(&RetryPolicy::default())
            .await
            .context("failed to get certificate")?;
        Ok((cert_chain, key_pair.serialize_pem()))
    }
}

pub(super) async fn obtain_account(cfg: &TlsConfig, staging: bool) -> Result<Account> {
    let creds_path = cfg.cert_dir.join("acme-account.json");
    if let Some(creds) = tokio::fs::read(&creds_path)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<AccountCredentials>(&b).ok())
    {
        match account_builder(cfg)?.from_credentials(creds).await {
            Ok(account) => {
                info!("loaded existing ACME account");
                return Ok(account);
            }
            Err(e) => warn!(error = %e, "stored ACME account invalid, creating a new one"),
        }
    }
    let directory = match &cfg.acme_directory {
        Some(url) => url.as_str(),
        None if staging => LetsEncrypt::Staging.url(),
        None => LetsEncrypt::Production.url(),
    };
    let (account, credentials) = account_builder(cfg)?
        .create(
            &NewAccount {
                contact: &[&format!("mailto:{}", cfg.acme_email)],
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            directory.to_string(),
            None,
        )
        .await
        .context("failed to create ACME account")?;
    if let Ok(json) = serde_json::to_vec(&credentials) {
        let _ = tokio::fs::write(&creds_path, json).await;
    }
    info!(staging, directory, "created ACME account");
    Ok(account)
}

fn account_builder(cfg: &TlsConfig) -> Result<instant_acme::AccountBuilder> {
    Ok(match &cfg.acme_ca_root {
        Some(pem) => Account::builder_with_root(pem)
            .with_context(|| format!("cannot load ACME CA root {}", pem.display()))?,
        None => Account::builder()?,
    })
}

/// Poll an order to `Ready`, or fail WITH the CA's reason. `poll_ready` returns
/// `Ok(Invalid)` (not `Err`) when a challenge fails validation; finalizing anyway yields an
/// opaque `orderNotReady` and hides the one fact an operator needs (NXDOMAIN, wrong TXT,
/// CAA, timeout…). Re-fetch each authorization and lift its challenge `error` into ours.
async fn await_order_ready(order: &mut instant_acme::Order) -> Result<()> {
    let status = order
        .poll_ready(&RetryPolicy::default())
        .await
        .context("order did not become ready")?;
    if status == OrderStatus::Ready {
        return Ok(());
    }
    let mut reasons = Vec::new();
    let mut authorizations = order.authorizations();
    while let Some(auth) = authorizations.next().await {
        let Ok(mut auth) = auth else { continue };
        let Ok(state) = auth.refresh().await else {
            continue;
        };
        for problem in state.challenges.iter().filter_map(|c| c.error.as_ref()) {
            reasons.push(format!("{}: {problem}", state.identifier()));
        }
    }
    if reasons.is_empty() {
        anyhow::bail!("ACME order {status:?} (CA gave no challenge error)");
    }
    anyhow::bail!("ACME order {status:?}: {}", reasons.join("; "))
}
