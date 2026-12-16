//! SNS event authentication (§4(e), P0-MAIL-9).
//!
//! Events reach us by SQS ([`crate::events`]), from a queue only our topic may send to; nothing
//! here is public. The signature is still checked in full, as defence in depth: a queue policy
//! is one IAM statement away from letting something else in. A valid SNS signature only proves that *some* AWS topic sent the body: anyone can make a topic
//! in their own account and have AWS sign a forged complaint naming another project's message,
//! pushing that project over its reputation gate. So a body is accepted only if its `TopicArn` is
//! byte-equal to our one configured topic **and** it is signed (v2, SHA-256) by a cert fetched from
//! the pinned `sns.<region>.amazonaws.com` host **and** it is fresh. Every cheap check runs before
//! the cert is fetched, so a hostile body can't make us fetch anything for a topic that isn't ours.
//!
//! Replay is not checked here: the server records `MessageId` in the same transaction that applies
//! the event (so an SNS retry after a crash still lands). Which project an event belongs to is not
//! decided here either — see [`parse_ses_event`].

mod certs;
mod checks;
mod fetch;
mod ses;

use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use rsa::RsaPublicKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::DecodePublicKey;
use rsa::signature::Verifier as _;
use serde::Deserialize;
use sha2::Sha256;

use certs::{CachedCert, CertStore};

pub use certs::{FETCHED_MAX, TRUSTED_MAX};
pub use checks::{
    DEAD_LETTER_RETENTION_SECS, EVENTS_QUEUE_RETENTION_SECS, MAX_AGE_SECS, MAX_SKEW_SECS,
};
pub use fetch::{CertFetcher, HttpsCertFetcher, MAX_CERT_BYTES};
pub use ses::{MAX_EVENT_RECIPIENTS, SES_TOPIC_VALIDATED, parse_ses_event};

/// SNS bodies are at most 256 KiB of message plus a small envelope; past this it isn't SNS.
pub const MAX_BODY_BYTES: usize = 256 * 1024;

pub struct SnsConfig {
    pub region: String,
    pub topic_arn: String,
}

/// An SNS `Notification` for our topic, signature verified. (SQS confirms its own subscription,
/// so `SubscriptionConfirmation` and `UnsubscribeConfirmation` are refused as malformed.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub message_id: String,
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SnsError {
    #[error("malformed SNS body: {0}")]
    Malformed(String),
    #[error("SNS topic is not the configured one")]
    WrongTopic,
    #[error("SNS SignatureVersion must be 2")]
    BadSignatureVersion,
    #[error("SNS SigningCertURL is not the pinned SNS host")]
    BadCertUrl,
    #[error("fetching the SNS signing cert: {0}")]
    CertFetch(String),
    #[error("unusable SNS signing cert: {0}")]
    BadCert(String),
    #[error("SNS signature does not verify")]
    BadSignature,
    #[error("SNS Timestamp is more than a day old or an hour ahead")]
    Stale,
}

impl SnsError {
    /// Our side couldn't check it now (the cert fetch failed); it may verify later.
    pub fn is_transient(&self) -> bool {
        matches!(self, SnsError::CertFetch(_))
    }
}

/// The envelope fields we read. Unknown fields are ignored (SNS adds e.g. `UnsubscribeURL`);
/// a duplicated known field is a serde error, so two parsers can never disagree on a value.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Envelope {
    #[serde(rename = "Type")]
    ty: String,
    message_id: String,
    topic_arn: String,
    message: String,
    timestamp: String,
    signature_version: String,
    signature: String,
    #[serde(rename = "SigningCertURL")]
    signing_cert_url: String,
    subject: Option<String>,
}

pub struct SnsVerifier {
    cfg: SnsConfig,
    certs: CertStore,
}

impl SnsVerifier {
    /// Refuses a region or topic that isn't a plain `aws`-partition shape, so a typo in config
    /// fails at boot instead of silently refusing every event.
    pub fn new(cfg: SnsConfig, fetcher: Arc<dyn CertFetcher>) -> anyhow::Result<Self> {
        if !checks::valid_region(&cfg.region) {
            anyhow::bail!("SNS region {:?} is not an aws-partition region", cfg.region);
        }
        if !checks::valid_topic_arn(&cfg.topic_arn, &cfg.region) {
            anyhow::bail!(
                "SNS topic {:?} is not arn:aws:sns:{}:<account>:<name>",
                cfg.topic_arn,
                cfg.region
            );
        }
        Ok(Self {
            cfg,
            certs: CertStore::new(fetcher),
        })
    }

    /// Keep the trusted signing certs in `path` (the edge's spool dir), so a restart doesn't
    /// start with a cold cache; see [`certs`].
    pub fn with_cert_file(mut self, path: &Path) -> Self {
        let region = self.cfg.region.clone();
        self.certs = self
            .certs
            .with_file(path, |u| checks::valid_cert_url(u, &region));
        self
    }

    /// Authenticate one SNS envelope. `now_unix` is injected so tests can pin the clock.
    pub async fn verify(&self, body: &[u8], now_unix: u64) -> Result<Verified, SnsError> {
        if body.len() > MAX_BODY_BYTES {
            return Err(SnsError::Malformed("body too large".into()));
        }
        let env: Envelope = serde_json::from_slice(body)
            .map_err(|_| SnsError::Malformed("not an SNS envelope".into()))?;
        if env.ty != "Notification" {
            return Err(SnsError::Malformed("Type is not Notification".into()));
        }
        // Cheap checks first: nothing is fetched for a topic that isn't ours.
        if env.topic_arn.as_bytes() != self.cfg.topic_arn.as_bytes() {
            return Err(SnsError::WrongTopic);
        }
        if env.signature_version != "2" {
            return Err(SnsError::BadSignatureVersion);
        }
        if env.message_id.is_empty()
            || env.message_id.len() > 128
            || !env.message_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(SnsError::Malformed("MessageId".into()));
        }
        match checks::fresh(&env.timestamp, now_unix) {
            None => return Err(SnsError::Malformed("Timestamp".into())),
            Some(false) => return Err(SnsError::Stale),
            Some(true) => {}
        }
        if !checks::valid_cert_url(&env.signing_cert_url, &self.cfg.region) {
            return Err(SnsError::BadCertUrl);
        }
        let to_sign = string_to_sign(&env);
        let sig = base64::engine::general_purpose::STANDARD
            .decode(env.signature.as_bytes())
            .map_err(|_| SnsError::BadSignature)?;
        let sig = Signature::try_from(sig.as_slice()).map_err(|_| SnsError::BadSignature)?;

        let cert = self.certs.get(&env.signing_cert_url).await?;
        // The validity window is checked on every use, not just at fetch, so a cached cert can't
        // outlive its `notAfter`.
        let now = i64::try_from(now_unix).unwrap_or(i64::MAX);
        if now < cert.not_before || now > cert.not_after {
            return Err(SnsError::BadCert("outside its validity period".into()));
        }
        VerifyingKey::<Sha256>::new(cert.key.clone())
            .verify(to_sign.as_bytes(), &sig)
            .map_err(|_| SnsError::BadSignature)?;
        // Only now is it known to be the cert SNS signs our topic with.
        self.certs.verified(&env.signing_cert_url, &cert).await;

        Ok(Verified {
            message_id: env.message_id,
            message: env.message,
        })
    }
}

/// PEM X.509 → its RSA SubjectPublicKeyInfo and validity window. Chain trust isn't checked here:
/// it comes from fetching only from the pinned host over webpki-verified HTTPS.
fn parse_cert(pem_bytes: &[u8]) -> Result<CachedCert, SnsError> {
    let bad = |m: &str| SnsError::BadCert(m.into());
    let pem = pem_bytes;
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem).map_err(|_| bad("not PEM"))?;
    if pem.label != "CERTIFICATE" {
        return Err(bad("PEM is not a CERTIFICATE"));
    }
    let cert = pem.parse_x509().map_err(|_| bad("not X.509"))?;
    // `from_public_key_der` insists on the rsaEncryption OID, so an EC/other key is refused here.
    let key = RsaPublicKey::from_public_key_der(cert.public_key().raw)
        .map_err(|_| bad("not an RSA key"))?;
    let v = cert.validity();
    Ok(CachedCert {
        key,
        not_before: v.not_before.timestamp(),
        not_after: v.not_after.timestamp(),
        pem: Arc::from(pem_bytes),
    })
}

/// The AWS-documented canonical string for a `Notification`: selected keys in byte order, each as
/// `key\nvalue\n`; `Subject` only when present.
fn string_to_sign(env: &Envelope) -> String {
    let mut fields: Vec<(&str, &str)> =
        vec![("Message", &env.message), ("MessageId", &env.message_id)];
    if let Some(s) = &env.subject {
        fields.push(("Subject", s));
    }
    fields.push(("Timestamp", &env.timestamp));
    fields.push(("TopicArn", &env.topic_arn));
    fields.push(("Type", &env.ty));
    let mut s = String::new();
    for (k, v) in fields {
        s.push_str(k);
        s.push('\n');
        s.push_str(v);
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests;
