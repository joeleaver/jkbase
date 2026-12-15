//! DKIM keys (design §4(c)): one RSA-2048 key per mail domain per selector, rotated between the two
//! selectors every tenant pre-publishes a CNAME for (`jk1`, `jk2`). The private half is host-held
//! and leaves the host only to the delivery backend (P0-MAIL-8, M2); nothing here emits it.

use anyhow::{Context, Result};
use base64::Engine;
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey};
use serde::{Deserialize, Serialize};

/// RSA modulus size. SES documents 1024 and 2048 for BYODKIM signing (S1 showed it *accepts*
/// larger keys at identity creation, but signing support is only documented to 2048), and Ed25519
/// DKIM (RFC 8463) isn't verified widely enough to sign with alone.
pub const DKIM_RSA_BITS: usize = 2048;

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// The two DKIM selectors. Fixed, because a key can only move to a selector the tenant already has
/// a `<sel>._domainkey` CNAME for — rotation alternates between them, never mints a third.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Selector {
    Jk1,
    Jk2,
}

impl Selector {
    pub const ALL: [Selector; 2] = [Selector::Jk1, Selector::Jk2];

    pub fn as_str(self) -> &'static str {
        match self {
            Selector::Jk1 => "jk1",
            Selector::Jk2 => "jk2",
        }
    }

    /// The selector a rotation away from `self` moves to.
    pub fn other(self) -> Selector {
        match self {
            Selector::Jk1 => Selector::Jk2,
            Selector::Jk2 => Selector::Jk1,
        }
    }

    pub fn parse(s: &str) -> Option<Selector> {
        match s {
            "jk1" => Some(Selector::Jk1),
            "jk2" => Some(Selector::Jk2),
            _ => None,
        }
    }
}

impl std::fmt::Display for Selector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A DKIM keypair at rest. `private_pkcs8_b64` is the PKCS#8 DER private key, base64 — host-only
/// (P0-MAIL-8). Deliberately NOT `Debug`: a `tracing::debug!(?key)` would dump the private key.
#[derive(Clone, Serialize, Deserialize)]
pub struct DkimKey {
    pub selector: Selector,
    pub private_pkcs8_b64: String,
    /// SubjectPublicKeyInfo DER, base64: exactly the DKIM `p=` value.
    pub public_spki_b64: String,
    pub created_unix: u64,
}

/// Generate a fresh RSA-2048 DKIM key for `selector`. CPU-bound (tens to hundreds of ms in an
/// optimised build): call it from `spawn_blocking`, behind the server's keygen permit, never on a
/// request's async path.
pub fn generate_dkim_key(selector: Selector, now: u64) -> Result<DkimKey> {
    use argon2::password_hash::rand_core::OsRng;
    let private = rsa::RsaPrivateKey::new(&mut OsRng, DKIM_RSA_BITS).context("RSA keygen")?;
    let private_der = private.to_pkcs8_der().context("encode DKIM private key")?;
    let public_der = private
        .to_public_key()
        .to_public_key_der()
        .context("encode DKIM public key")?;
    Ok(DkimKey {
        selector,
        private_pkcs8_b64: B64.encode(private_der.as_bytes()),
        public_spki_b64: B64.encode(public_der.as_bytes()),
        created_unix: now,
    })
}

/// The DKIM key record (RFC 6376 §3.6.1) published at `<sel>.<dom-id>.dkim.m.{domain}`.
pub fn dkim_txt_value(public_spki_b64: &str) -> String {
    format!("v=DKIM1; k=rsa; p={public_spki_b64}")
}

/// A TXT value as DNS character-strings: quoted, at most 255 bytes each. A 2048-bit `p=` is ~400
/// bytes, past one string's limit, so the record must be split; values are plain ASCII with no
/// quotes or backslashes (we build every one), so no escaping is needed.
pub fn txt_wire_content(value: &str) -> String {
    debug_assert!(value.is_ascii() && !value.contains(['"', '\\']));
    value
        .as_bytes()
        .chunks(255)
        .map(|c| format!("\"{}\"", String::from_utf8_lossy(c)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The logical value of a TXT record as a provider or resolver returns it: the quoted
/// character-strings concatenated (`"ab" "cd"` → `abcd`), or the content as-is if it isn't quoted.
/// Used to compare what's published against what we want regardless of how it was chunked.
pub fn normalize_txt(content: &str) -> String {
    let content = content.trim();
    if !content.starts_with('"') {
        return content.to_string();
    }
    let mut out = String::with_capacity(content.len());
    let mut in_str = false;
    let mut escaped = false;
    for ch in content.chars() {
        if in_str {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            } else {
                out.push(ch);
            }
        } else if ch == '"' {
            in_str = true;
        }
    }
    out
}
