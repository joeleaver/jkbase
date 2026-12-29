use anyhow::Result;
use argon2::password_hash::SaltString;
use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use base64::Engine;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tenant {
    pub id: String,
    pub email: String,
    pub password_hash: Option<String>,
    pub created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiToken {
    pub id: String,
    pub tenant_id: String,
    pub name: String,
    pub token_hash: String,
    pub created_at: u64,
}

/// A token being made: as its owner gets it, this once, and as the store keeps it.
pub struct NewApiToken {
    pub raw: String,
    pub token: ApiToken,
}

impl NewApiToken {
    /// Runs Argon2 ([`hash_token`]): the hash is what a server from before fingerprints checks.
    pub fn make(tenant_id: &str, name: &str) -> Result<Self> {
        let raw = generate_token();
        let token = ApiToken {
            id: generate_id(),
            tenant_id: tenant_id.to_string(),
            name: name.to_string(),
            token_hash: hash_token(&raw)?,
            created_at: timestamp(),
        };
        Ok(Self { raw, token })
    }

    /// What the store finds the token by.
    pub fn fingerprint(&self) -> String {
        token_fingerprint(&self.raw)
    }
}

/// `jkb_` and 256 bits from the OS CSPRNG: enough to be found by a fast hash
/// ([`token_fingerprint`]).
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkb_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// A random DNS label (128 bits from the OS CSPRNG, lowercase hex — DNS is
/// case-insensitive, so base64 would lose entropy) for a wildcard domain's ACME
/// CNAME delegation target. Unguessable and per-domain: it is the only name the
/// platform will ever publish that domain's DNS-01 answer under.
pub fn generate_dns_label() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 32 bytes from the OS CSPRNG, for a platform secret kept in the store.
pub fn generate_secret_bytes() -> Vec<u8> {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.to_vec()
}

/// A tenant's wildcard claim proof for `host`: `(TXT token, ACME delegation label)`,
/// both HMAC-SHA256 under the platform's `domain_claims` secret over (tenant, host,
/// generation). Deterministic per (tenant, host, generation), so re-claiming an
/// UNVERIFIED name — or having a squatter take the pending row over — never changes the
/// records the tenant published; the generation rotates only when a verified claim is
/// released, so records a former owner left in DNS stop proving anything for them.
/// Unguessable ACROSS tenants (the key never leaves the store), so nobody can predict
/// or publish another tenant's proof. The label is 128 bits of lowercase hex (a DNS
/// label), the token is the familiar `jkb_` + 256-bit base64url.
pub fn wildcard_claim_proof(
    secret: &[u8],
    tenant_id: &str,
    host: &str,
    generation: u64,
) -> (String, String) {
    use hmac::{Hmac, Mac};
    let mac = |purpose: &str| {
        let mut m = <Hmac<sha2::Sha256> as Mac>::new_from_slice(secret)
            .expect("HMAC accepts any key length");
        for part in [purpose, tenant_id, host] {
            m.update(part.as_bytes());
            m.update(&[0]);
        }
        m.update(&generation.to_be_bytes());
        m.finalize().into_bytes()
    };
    let token = format!(
        "jkb_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac("jkbase-wildcard-txt"))
    );
    let label = mac("jkbase-wildcard-acme")[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    (token, label)
}

pub fn generate_id() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Mint a per-project git-push token (the Basic-auth password `git push` sends).
/// Distinct `jkbg_` prefix so it can't be confused with a tenant API token, and
/// 256 bits of entropy so it's safe to index by a fast hash (see
/// [`token_fingerprint`]).
pub fn generate_git_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkbg_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint an S3 access-key id — the PUBLIC identifier a tenant puts in their SDK
/// config. It travels in the SigV4 `Credential` scope (`{akid}/{date}/...`), which
/// splits on `/`, so it must stay `/`-free: uppercase hex keeps it `[A-Z0-9]` and
/// AWS-AKID-shaped (20 chars) for SDK familiarity. 64 bits of entropy — it's only
/// an identifier, not a secret.
pub fn generate_access_key_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut s = String::with_capacity(20);
    s.push_str("JKBA");
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Mint an S3 secret access key (240 bits). Used ONLY as SigV4 HMAC key material —
/// it never appears in a URL, so URL-safe base64 is for tenant copy/paste ergonomics
/// rather than correctness. Shown once at creation and stored at rest in the control
/// db (it must be recoverable to verify signatures, unlike argon2'd passwords).
pub fn generate_secret_access_key() -> String {
    let mut bytes = [0u8; 30];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Mint a managed-DB access-key id — the PUBLIC identifier the reach-plane preamble
/// carries (`{akid, secret}`). A distinct `JKBD` prefix (vs the S3 `JKBA`) keeps the DB
/// keyspace visibly separate; combined with a separate control-db table this is the
/// [R2] partition — an S3 key can never resolve on the DB path and vice versa. 64 bits
/// of entropy: it's an identifier, not a secret. `[A-Z0-9]`, 20 chars, AKID-shaped.
pub fn generate_db_access_key_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut s = String::with_capacity(20);
    s.push_str("JKBD");
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Mint a managed-DB access-key secret (240 bits). UNLIKE the S3 secret it is NEVER
/// stored — only its [`token_fingerprint`] is — so the high entropy makes the sha256
/// preimage-safe (the git-token rationale). Distinct `jkbd_` prefix so a leaked secret
/// is self-identifying and can't be mistaken for a git (`jkbg_`) or tenant (`jkb_`) token.
/// Shown once at mint.
pub fn generate_db_secret() -> String {
    let mut bytes = [0u8; 30];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkbd_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint a managed-DB reach-plane **splice secret** (256-bit) — the per-deploy host→agent
/// shared secret the edge presents on `/_jkbase/db` and the in-VM agent verifies before
/// splicing ([R3]). Distinct `jkbs_` prefix so a leaked value is self-identifying. Stored
/// host-side (control db + the per-VM metadata image), never tenant-facing.
pub fn generate_splice_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkbs_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint a per-deploy rhypedb admin bearer (256-bit) — the `RHYPEDB_ADMIN_TOKEN` the agent
/// injects into the DB's process env to authorize `/admin/*` (backup stream) over loopback.
/// Distinct `jkba_` prefix so a leaked value is self-identifying (vs the `jkbs_` splice
/// secret). Stored host-side (control db + the per-VM metadata image), never tenant-facing,
/// rotated every deploy so a leak dies at the next deploy ([RB1]).
pub fn generate_rhypedb_admin_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkba_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint a per-VM **L4 transit secret** (256-bit) — the host↔guest shared key that
/// authenticates every L4 UDP transit datagram (`l4_transit::seal`/`open`), so a co-tenant on
/// the L2 bridge can't inject into the agent's land-forward. Distinct `jkbl_` prefix so a
/// leaked value is self-identifying. Unlike the DB splice secret this is minted for ANY
/// project with `[l4.*]` (not only managed-DB projects). Stored host-side (control db + the
/// per-VM `_l4.json`), never tenant-facing.
pub fn generate_l4_transit_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkbl_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint a project's inbound-mail signing secret (M4): the HMAC key the server signs each
/// delivered message's POST with and the app verifies (`JKBASE_MAIL_SIGNING_SECRET`).
pub fn generate_mail_signing_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkms_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Generate a 32-byte Ed25519 signing seed — the per-project jkbase-Auth PRIVATE key material
/// (P3). Uses the same `OsRng.fill_bytes` as the rest of the minting family; the seed becomes a
/// keypair via `jose::SigningKeypair::from_seed` and is stored base64url'd, host-only and never
/// emitted (P0-AUTH-2 — only the derived public key is published via JWKS).
pub fn generate_signing_seed() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

/// Mint a public, non-secret jkbase-Auth issuer-key HANDLE (`key_id`) — used only to address a key
/// for list/revoke. The credential itself is the `jkbk_` secret ([`generate_issuer_key`]); this id
/// is safe to log/show. `JKBK` prefix + hex, AKID-shaped (`[A-Z0-9]`, 20 chars) like the S3/DB ids.
pub fn generate_issuer_key_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut s = String::with_capacity(20);
    s.push_str("JKBK");
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Mint a jkbase-Auth **issuer key** secret (256-bit) — the `jkbk_` bearer a tenant's own backend
/// presents to the `auth.` mint endpoint to have a per-end-user JWT signed. UNLIKE the S3 secret it
/// is NEVER stored — only its [`token_fingerprint`] is — so the high entropy makes sha256
/// preimage-safe. Distinct `jkbk_` prefix so a leaked value is self-identifying (vs the `jkbd_` DB
/// secret, `jkbg_` git, `jkb_` tenant). Shown once at mint.
pub fn generate_issuer_key() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkbk_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint a managed-mail **sending key** secret (256-bit, `jkmk_`): the bearer an app presents to
/// the send API. Never stored — only its [`token_fingerprint`] is. Shown once at creation.
pub fn generate_mail_key() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    format!(
        "jkmk_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

/// Mint a public, non-secret mail-key handle (`JKMK` + 16 hex), for list/revoke only.
pub fn generate_mail_key_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut s = String::with_capacity(20);
    s.push_str("JKMK");
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Mint a mail domain's id (`dom-` + 32 lowercase hex = 128 random bits), the label that names its
/// records in jkbase's zone (`jk1.<id>.dkim.m.{domain}`, `<id>.bounce.m.{domain}`). Random and
/// never reused, so a CNAME left behind in a former owner's zone can never come to resolve to a
/// key another tenant controls. Public (it's in the tenant's DNS), not a secret.
pub fn generate_mail_dom_id() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let mut s = String::with_capacity(36);
    s.push_str("dom-");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Mint an id for managed mailboxes: `prefix-` + 32 lowercase hex (128 random bits), safe as a DNS
/// label. Never reused, so nothing filed under it can become another customer's. Not a secret.
pub fn generate_mailbox_id(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

/// Mint the secret of a mailbox's setup link (64 hex, 256 bits). The store keeps its hash.
pub fn generate_setup_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Mint the password of the host's own account in one mail VM (64 hex, 256 bits); the VM takes only
/// plain characters (`jkbase_common::mailbox::MailboxFacts::validate`).
pub fn generate_mail_management_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `s` has the form [`generate_mailbox_id`] gives.
pub fn is_mailbox_id(prefix: &str, s: &str) -> bool {
    let hex = s.strip_prefix(prefix).and_then(|r| r.strip_prefix('-'));
    hex.is_some_and(|h| h.len() == 32 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// Mint a project's outbound-mail id (16 lowercase hex = 64 random bits), minted when outbound is
/// first requested. It names the project's provider tenants (`prj-<id>-tx`) and keys its gate
/// counters and suppression list, so nothing tenant-chosen reaches a provider resource name, and a
/// slug re-created by anyone starts clean. Not a secret.
pub fn generate_mail_outbound_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Mint a send id (`snd_` + 32 lowercase hex): names one authorized message in the ledger, the
/// spool and the Message-ID's local part.
pub fn generate_mail_send_id() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("snd_{hex}")
}

/// SHA-256 (hex) fingerprint of a high-entropy token, used to store and look up
/// the per-project git-push token WITHOUT keeping the plaintext. A 256-bit random
/// token makes SHA-256 preimage-resistant (unlike a low-entropy password, which
/// needs argon2), and a single keyed lookup by fingerprint avoids the argon2
/// full-table scan that `authenticate` does — which would be a DoS amplifier on
/// the unauthenticated, attacker-reachable git endpoint.
pub fn token_fingerprint(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(token.as_bytes());
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Const-time check that `presented_secret` hashes to `stored_fingerprint`
/// (`sha256` hex). Compares the two 64-byte digests with an XOR accumulator so it
/// can't leak, via early-exit timing, how many leading digest bytes matched — the same
/// discipline the git-push and webhook paths use. Used to verify a managed-DB
/// access-key secret against its at-rest fingerprint without storing the secret.
pub fn fingerprint_eq(presented_secret: &str, stored_fingerprint: &str) -> bool {
    let computed = token_fingerprint(presented_secret);
    let (a, b) = (computed.as_bytes(), stored_fingerprint.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn hash_token(token: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(token.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("failed to hash token: {e}"))?;
    Ok(hash.to_string())
}

pub fn verify_token(token: &str, hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(token.as_bytes(), &parsed)
        .is_ok()
}

pub fn hash_password(password: &str) -> Result<String> {
    hash_token(password)
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    verify_token(password, hash)
}

pub fn timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Unix time in milliseconds — used where sub-second ordering matters (e.g. the managed-DB
/// backup catalog's `created_at_ms`).
pub fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Mint a managed-DB backup id: `bkp_<unix_ms>_<8 hex>`. Time-prefixed so ids sort by age,
/// with random entropy so two backups in the same millisecond don't collide. Only
/// `[a-z0-9_]`, so it is a safe object-store key component (`{project_id}/{backup_id}.tar`).
pub fn generate_backup_id() -> String {
    let mut bytes = [0u8; 8];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(16);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("bkp_{}_{}", timestamp_ms(), hex)
}

#[cfg(test)]
mod tests {
    use super::{generate_dns_label, wildcard_claim_proof};

    #[test]
    fn wildcard_proofs_are_stable_per_tenant_and_distinct_across_tenants_and_keys() {
        let k = [7u8; 32];
        let a = wildcard_claim_proof(&k, "t1", "*.play.example.com", 0);
        // Stable: re-claims keep the tenant's published records valid.
        assert_eq!(a, wildcard_claim_proof(&k, "t1", "*.play.example.com", 0));
        assert!(a.0.starts_with("jkb_"));
        assert_eq!(a.1.len(), 32);
        assert!(
            a.1.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        // Another tenant, host or platform key → unrelated values.
        for other in [
            wildcard_claim_proof(&k, "t2", "*.play.example.com", 0),
            wildcard_claim_proof(&k, "t1", "*.other.example.com", 0),
            wildcard_claim_proof(&[8u8; 32], "t1", "*.play.example.com", 0),
            // Field boundaries are delimited: ("t1*", ".play…") ≠ ("t1", "*.play…").
            wildcard_claim_proof(&k, "t1*", ".play.example.com", 0),
            // A rotated generation (a released verified claim) → new records.
            wildcard_claim_proof(&k, "t1", "*.play.example.com", 1),
        ] {
            assert_ne!(a.0, other.0);
            assert_ne!(a.1, other.1);
        }
    }

    #[test]
    fn dns_labels_are_unique_unguessable_lowercase_hex() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            let l = generate_dns_label();
            // 128 bits → 32 hex chars: a valid DNS label (≤63), case-stable under DNS
            // folding, and never equal to another domain's.
            assert_eq!(l.len(), 32);
            assert!(
                l.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            );
            assert!(seen.insert(l), "duplicate delegation label");
        }
        // Not a counter / not low-entropy: bits vary across the whole label.
        let a = generate_dns_label();
        let b = generate_dns_label();
        let differing = a.bytes().zip(b.bytes()).filter(|(x, y)| x != y).count();
        assert!(differing > 8, "{a} vs {b}");
    }
}
