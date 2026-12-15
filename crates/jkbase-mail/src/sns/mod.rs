//! SNS event authentication (§4(e), P0-MAIL-9).
//!
//! A valid SNS signature only proves that *some* AWS topic sent the body: anyone can make a topic
//! in their own account and have AWS sign a forged complaint naming another project's message,
//! pushing that project over its reputation gate. So a body is accepted only if its `TopicArn` is
//! byte-equal to our one configured topic **and** it is signed (v2, SHA-256) by a cert fetched from
//! the pinned `sns.<region>.amazonaws.com` host **and** it is fresh. Every cheap check runs before
//! the cert is fetched, so a hostile body can't make us fetch anything for a topic that isn't ours.
//!
//! Replay is not checked here: the server records `MessageId` in the same transaction that applies
//! the event (so an SNS retry after a crash still lands). Which project an event belongs to is not
//! decided here either — see [`parse_ses_event`].

mod checks;
mod fetch;
mod ses;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::Engine as _;
use rsa::RsaPublicKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::DecodePublicKey;
use rsa::signature::Verifier as _;
use serde::Deserialize;
use sha2::Sha256;

use crate::api::TokenBucket;

pub use checks::MAX_SKEW_SECS;
pub use fetch::{CertFetcher, HttpsCertFetcher, MAX_CERT_BYTES};
pub use ses::{MAX_EVENT_RECIPIENTS, parse_ses_event};

/// SNS bodies are at most 256 KiB of message plus a small envelope; past this it isn't SNS.
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// Signing certs cached. SNS rotates its cert rarely, so a handful of entries is plenty; the
/// bound only stops a stream of distinct (pinned-host) URLs from growing memory.
const CERT_CACHE_MAX: usize = 32;

pub struct SnsConfig {
    pub region: String,
    pub topic_arn: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verified {
    Notification {
        message_id: String,
        message: String,
    },
    /// The caller GETs `subscribe_url` (already host-checked) to confirm. Its client must not
    /// follow redirects, or the host check is moot.
    SubscriptionConfirmation {
        subscribe_url: String,
    },
    UnsubscribeConfirmation,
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
    #[error("SNS Timestamp is more than an hour from now")]
    Stale,
    #[error("SNS SubscribeURL is not the pinned SNS host")]
    BadSubscribeUrl,
    #[error("SNS cert fetches are over their rate")]
    Busy,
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
    token: Option<String>,
    #[serde(rename = "SubscribeURL")]
    subscribe_url: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Notification,
    Subscribe,
    Unsubscribe,
}

#[derive(Clone)]
struct CachedCert {
    key: RsaPublicKey,
    not_before: i64,
    not_after: i64,
}

#[derive(Default)]
struct CertCache {
    map: HashMap<String, CachedCert>,
    order: VecDeque<String>,
}

pub struct SnsVerifier {
    cfg: SnsConfig,
    fetcher: Arc<dyn CertFetcher>,
    cache: Mutex<CertCache>,
    /// Meters cert fetches: distinct `*.pem` names on the pinned host each cost an outbound
    /// HTTPS fetch. SNS rotates its signing cert rarely, so a handful a minute is plenty.
    fetches: Mutex<TokenBucket>,
}

/// Cert fetches: a burst of [`CERT_FETCH_BURST`], then one per [`CERT_FETCH_EVERY_SECS`].
const CERT_FETCH_BURST: u32 = 4;
const CERT_FETCH_EVERY_SECS: f64 = 15.0;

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
            fetcher,
            cache: Mutex::new(CertCache::default()),
            fetches: Mutex::new(TokenBucket::new(
                CERT_FETCH_BURST,
                1.0 / CERT_FETCH_EVERY_SECS,
            )),
        })
    }

    /// Authenticate one POST body. `now_unix` is injected so tests can pin the clock.
    pub async fn verify(&self, body: &[u8], now_unix: u64) -> Result<Verified, SnsError> {
        if body.len() > MAX_BODY_BYTES {
            return Err(SnsError::Malformed("body too large".into()));
        }
        let env: Envelope = serde_json::from_slice(body)
            .map_err(|_| SnsError::Malformed("not an SNS envelope".into()))?;
        let kind = match env.ty.as_str() {
            "Notification" => Kind::Notification,
            "SubscriptionConfirmation" => Kind::Subscribe,
            "UnsubscribeConfirmation" => Kind::Unsubscribe,
            _ => return Err(SnsError::Malformed("unknown Type".into())),
        };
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
        if kind == Kind::Subscribe {
            let url = env.subscribe_url.as_deref().unwrap_or("");
            if !checks::valid_subscribe_url(url, &self.cfg.region) {
                return Err(SnsError::BadSubscribeUrl);
            }
        }
        let to_sign = string_to_sign(&env, kind)?;
        let sig = base64::engine::general_purpose::STANDARD
            .decode(env.signature.as_bytes())
            .map_err(|_| SnsError::BadSignature)?;
        let sig = Signature::try_from(sig.as_slice()).map_err(|_| SnsError::BadSignature)?;

        let key = self.cert_key(&env.signing_cert_url, now_unix).await?;
        VerifyingKey::<Sha256>::new(key)
            .verify(to_sign.as_bytes(), &sig)
            .map_err(|_| SnsError::BadSignature)?;

        Ok(match kind {
            Kind::Notification => Verified::Notification {
                message_id: env.message_id,
                message: env.message,
            },
            Kind::Subscribe => Verified::SubscriptionConfirmation {
                subscribe_url: env.subscribe_url.unwrap_or_default(),
            },
            Kind::Unsubscribe => Verified::UnsubscribeConfirmation,
        })
    }

    /// The cert's RSA key, from cache or fetched (the URL is already pinned). The validity window
    /// is checked on every use, not just at fetch, so a cached cert can't outlive its `notAfter`.
    async fn cert_key(&self, url: &str, now_unix: u64) -> Result<RsaPublicKey, SnsError> {
        let cached = self.cache.lock().unwrap().map.get(url).cloned();
        let cert = match cached {
            Some(c) => c,
            None => {
                if !self.fetches.lock().unwrap().take_at(Instant::now()) {
                    return Err(SnsError::Busy);
                }
                // Fetched outside the lock: a slow fetch mustn't stall verification of cached certs.
                let pem = self
                    .fetcher
                    .fetch(url)
                    .await
                    .map_err(|e| SnsError::CertFetch(e.to_string()))?;
                let c = parse_cert(&pem)?;
                let mut cache = self.cache.lock().unwrap();
                if !cache.map.contains_key(url) {
                    while cache.map.len() >= CERT_CACHE_MAX {
                        let Some(old) = cache.order.pop_front() else {
                            break;
                        };
                        cache.map.remove(&old);
                    }
                    cache.order.push_back(url.to_owned());
                    cache.map.insert(url.to_owned(), c.clone());
                }
                c
            }
        };
        let now = i64::try_from(now_unix).unwrap_or(i64::MAX);
        if now < cert.not_before || now > cert.not_after {
            return Err(SnsError::BadCert("outside its validity period".into()));
        }
        Ok(cert.key)
    }
}

/// PEM X.509 → its RSA SubjectPublicKeyInfo and validity window. Chain trust isn't checked here:
/// it comes from fetching only from the pinned host over webpki-verified HTTPS.
fn parse_cert(pem: &[u8]) -> Result<CachedCert, SnsError> {
    let bad = |m: &str| SnsError::BadCert(m.into());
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
    })
}

/// The AWS-documented canonical string: selected keys in byte order, each as `key\nvalue\n`.
/// `Subject` is included only when present (Notification only).
fn string_to_sign(env: &Envelope, kind: Kind) -> Result<String, SnsError> {
    let missing = |k: &str| SnsError::Malformed(format!("{k} missing"));
    let mut fields: Vec<(&str, &str)> =
        vec![("Message", &env.message), ("MessageId", &env.message_id)];
    match kind {
        Kind::Notification => {
            if let Some(s) = &env.subject {
                fields.push(("Subject", s));
            }
        }
        Kind::Subscribe | Kind::Unsubscribe => {
            fields.push((
                "SubscribeURL",
                env.subscribe_url
                    .as_deref()
                    .ok_or_else(|| missing("SubscribeURL"))?,
            ));
        }
    }
    fields.push(("Timestamp", &env.timestamp));
    if kind != Kind::Notification {
        fields.push((
            "Token",
            env.token.as_deref().ok_or_else(|| missing("Token"))?,
        ));
    }
    fields.push(("TopicArn", &env.topic_arn));
    fields.push(("Type", &env.ty));
    let mut s = String::new();
    for (k, v) in fields {
        s.push_str(k);
        s.push('\n');
        s.push_str(v);
        s.push('\n');
    }
    Ok(s)
}

#[cfg(test)]
mod tests;
