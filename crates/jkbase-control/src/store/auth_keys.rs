//! jkbase-Auth (P3): per-project signing keys with rotation, and issuer keys.

use super::*;

/// base64url (no pad) — the encoding for jkbase-Auth key material at rest (private seed + public
/// key) and in emitted JWKs.
const B64URL: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// A jkbase-Auth **issuer key** (P3): the `jkbk_` bearer a tenant's own backend presents to the
/// `auth.` mint endpoint. Like [`DbAccessKey`] it stores ONLY the secret's sha256 fingerprint
/// ([R4]) and is `tenant_id`-bound so the mint path can re-check the project's current owner
/// (P0-AUTH-3) — a key orphaned by a crash-interrupted teardown can't be inherited by a recreated
/// same-slug project. `key_id` is a public, non-secret handle used only for list/revoke.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuerKey {
    pub key_id: String,
    pub project_id: String,
    /// The tenant that minted the key; re-checked against the project's current owner.
    /// `#[serde(default)]` so an older record deserializes (empty tenant → fails the re-bind → safe).
    #[serde(default)]
    pub tenant_id: String,
    /// SHA-256 (hex) of the secret. The plaintext is shown once at mint and never stored.
    pub token_fingerprint: String,
    /// Optional owner-supplied label (e.g. "web-backend"); never authoritative.
    pub label: String,
    pub created_unix: u64,
}

impl IssuerKey {
    /// Const-time check that `presented_secret` matches this key's stored fingerprint.
    pub fn verify_secret(&self, presented_secret: &str) -> bool {
        auth::fingerprint_eq(presented_secret, &self.token_fingerprint)
    }
}

/// One materialized Ed25519 signing key at rest. The `seed_b64` is the 32-byte PRIVATE seed
/// (base64url) — recoverable host-only, exactly like the S3 secret, and NEVER emitted; only
/// `public_b64` is published (JWKS). `kid` is `"{project_id}.{serial}"`. Deliberately NOT `Debug`
/// (P0-AUTH-2): a `tracing::debug!(?state)` would otherwise dump the private seed to logs.
#[derive(Clone, Serialize, Deserialize)]
pub struct StoredSigningKey {
    pub kid: String,
    pub seed_b64: String,
    pub public_b64: String,
    pub created_unix: u64,
}

/// A signing key that has been rotated out but is still inside the overlap window (P0-AUTH-4): its
/// PUBLIC half stays in JWKS until `retire_at` so tokens minted just before the rotation keep
/// verifying. The private seed is dropped at rotation — a retiring key can verify, never sign.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetiringKey {
    pub kid: String,
    pub public_b64: String,
    /// Unix time after which this key drops out of JWKS. Set to `rotation_time + window`, where the
    /// window is ≥ the max token TTL so no live token is stranded.
    pub retire_at: u64,
}

/// Per-project jkbase-Auth signing-key state. Exactly one CURRENT keypair (used to sign) plus the
/// set of `retiring` public keys still inside their retirement windows (P0-AUTH-4) — a Vec, not a
/// single slot, so BACK-TO-BACK soft rotations don't strand tokens minted under a key whose window
/// hasn't closed. `next_serial` monotonically numbers kids so a recreated key never reuses a retired
/// kid. Not `Debug` because it embeds the private-seed-bearing [`StoredSigningKey`] (P0-AUTH-2).
#[derive(Clone, Serialize, Deserialize)]
pub struct SigningKeyState {
    pub current: StoredSigningKey,
    /// Rotated-out public keys still within their `retire_at` windows (pruned on read/rotate;
    /// cleared on a HARD rotation). Bounded by [`Store::MAX_RETIRING_SIGNING_KEYS`].
    #[serde(default)]
    pub retiring: Vec<RetiringKey>,
    pub next_serial: u64,
}

impl Store {
    // -- jkbase-Auth signing keys (P3; see [`SigningKeyState`], P0-AUTH-2/4) --

    /// Rotation overlap window: a rotated-out key's PUBLIC half stays in JWKS this long so no live
    /// token is stranded (P0-AUTH-4). ≥ the max token TTL (24h) + clock skew.
    pub const AUTH_SIGNING_ROTATION_WINDOW_SECS: u64 = 24 * 3600 + 300;

    /// Hard cap on retiring public keys kept in a project's key state — bounds the persisted blob
    /// against a pathological rotate-in-a-loop. In-window keys past this many rotations are dropped
    /// oldest-first (only reachable by >32 rotations inside the 24h window, absurd for a signing key).
    pub const MAX_RETIRING_SIGNING_KEYS: usize = 32;

    /// Hard cap on issuer keys per project (mirrors [`Self::MAX_DB_ACCESS_KEYS_PER_PROJECT`]):
    /// bounds index growth and a compromised owner's blast radius.
    pub const MAX_AUTH_ISSUER_KEYS_PER_PROJECT: usize = 25;

    fn stored_key_from_seed(kid: String, seed: [u8; 32], now: u64) -> StoredSigningKey {
        let public = jose::SigningKeypair::from_seed(kid.clone(), seed).public_bytes();
        StoredSigningKey {
            kid,
            seed_b64: B64URL.encode(seed),
            public_b64: B64URL.encode(public),
            created_unix: now,
        }
    }

    fn keypair_from_stored(sk: &StoredSigningKey) -> Result<jose::SigningKeypair> {
        let raw = B64URL
            .decode(sk.seed_b64.as_bytes())
            .context("corrupt signing-key seed")?;
        let seed: [u8; 32] = raw
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("signing-key seed not 32 bytes"))?;
        Ok(jose::SigningKeypair::from_seed(sk.kid.clone(), seed))
    }

    /// A public JWK straight from stored `public_b64` (which is already the JWK `x` value), so a
    /// retiring key (whose private seed is gone) can still be published.
    fn jwk_from_public(kid: &str, public_b64: &str) -> jose::Jwk {
        jose::Jwk {
            kty: "OKP".into(),
            crv: "Ed25519".into(),
            use_: "sig".into(),
            alg: jose::ALG_EDDSA.into(),
            kid: kid.into(),
            x: public_b64.to_string(),
        }
    }

    /// The project's signing-key state, or `None` if it has never minted a token.
    pub fn get_signing_state(&self, project_id: &str) -> Result<Option<SigningKeyState>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(AUTH_SIGNING_KEYS)?;
        match table.get(project_id)? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// Load-or-mint the project's CURRENT signing keypair (lazy provision on first token mint). The
    /// private seed never leaves this process (P0-AUTH-2). The redb write txn serializes concurrent
    /// mints, so two callers can't race two serial-0 keys into existence.
    pub fn ensure_signing_key(&self, project_id: &str, now: u64) -> Result<jose::SigningKeypair> {
        // Fast path: after the first mint the key ALWAYS exists, so the steady state is a pure read.
        // Taking the global write lock + a durable commit on every mint would serialize all mints
        // (and every other control-plane write) through redb's single writer — a cross-tenant
        // throughput ceiling on the hot "signing oracle" path. Only the rare first-mint escalates.
        if let Some(state) = self.get_signing_state(project_id)? {
            return Self::keypair_from_stored(&state.current);
        }
        let txn = self.db.begin_write()?;
        let keypair = {
            let mut table = txn.open_table(AUTH_SIGNING_KEYS)?;
            // Re-check under the write lock: a concurrent first-mint may have provisioned the key
            // between our read above and acquiring this txn. redb serializes writers, so the loser
            // reads the winner's key instead of clobbering it (closes the TOCTOU).
            let existing: Option<SigningKeyState> = match table.get(project_id)? {
                Some(v) => Some(serde_json::from_slice(v.value())?),
                None => None,
            };
            match existing {
                Some(state) => Self::keypair_from_stored(&state.current)?,
                None => {
                    let kid = format!("{project_id}.0");
                    let seed = auth::generate_signing_seed();
                    let stored = Self::stored_key_from_seed(kid.clone(), seed, now);
                    let state = SigningKeyState {
                        current: stored,
                        retiring: Vec::new(),
                        next_serial: 1,
                    };
                    table.insert(project_id, serde_json::to_vec(&state)?.as_slice())?;
                    jose::SigningKeypair::from_seed(kid, seed)
                }
            }
        };
        txn.commit()?;
        Ok(keypair)
    }

    /// Build the project's public JWKS (current + previous-if-still-in-window). Empty `{keys:[]}` if
    /// the project has never minted — fail-closed (verifies nothing). Callers 404 a NONEXISTENT
    /// project before calling; an existing-but-unprovisioned project legitimately has an empty set.
    pub fn get_jwks(&self, project_id: &str, now: u64) -> Result<jose::Jwks> {
        let state = match self.get_signing_state(project_id)? {
            Some(s) => s,
            None => return Ok(jose::Jwks::default()),
        };
        let mut keys = vec![Self::jwk_from_public(
            &state.current.kid,
            &state.current.public_b64,
        )];
        for r in &state.retiring {
            if now < r.retire_at {
                keys.push(Self::jwk_from_public(&r.kid, &r.public_b64));
            }
        }
        Ok(jose::Jwks::new(keys))
    }

    /// Rotate the project's signing key (P0-AUTH-4). Mints a fresh CURRENT keypair under the next
    /// kid serial; the outgoing key's PUBLIC half becomes PREVIOUS with a retirement window (so live
    /// tokens keep verifying) UNLESS `hard` (compromise) — then it's dropped immediately (hard
    /// revoke). Provisions serial 0 if the project had no key yet. Returns the new keypair.
    pub fn rotate_signing_key(
        &self,
        project_id: &str,
        now: u64,
        hard: bool,
    ) -> Result<jose::SigningKeypair> {
        let txn = self.db.begin_write()?;
        let keypair = {
            let mut table = txn.open_table(AUTH_SIGNING_KEYS)?;
            let existing: Option<SigningKeyState> = match table.get(project_id)? {
                Some(v) => Some(serde_json::from_slice(v.value())?),
                None => None,
            };
            let (serial, retiring) = match existing {
                Some(state) => {
                    let retiring = if hard {
                        // Compromise: drop EVERY rotated-out key from JWKS immediately (hard revoke).
                        Vec::new()
                    } else {
                        // Carry forward the still-in-window retiring keys (so a prior soft rotation's
                        // cohort isn't stranded — P0-AUTH-4), prune expired ones, and add the
                        // outgoing current. Bound the set oldest-first against rotate-in-a-loop.
                        let mut r: Vec<RetiringKey> = state
                            .retiring
                            .into_iter()
                            .filter(|k| now < k.retire_at)
                            .collect();
                        r.push(RetiringKey {
                            kid: state.current.kid.clone(),
                            public_b64: state.current.public_b64.clone(),
                            retire_at: now + Self::AUTH_SIGNING_ROTATION_WINDOW_SECS,
                        });
                        if r.len() > Self::MAX_RETIRING_SIGNING_KEYS {
                            let overflow = r.len() - Self::MAX_RETIRING_SIGNING_KEYS;
                            r.drain(0..overflow);
                        }
                        r
                    };
                    (state.next_serial, retiring)
                }
                None => (0, Vec::new()),
            };
            let kid = format!("{project_id}.{serial}");
            let seed = auth::generate_signing_seed();
            let stored = Self::stored_key_from_seed(kid.clone(), seed, now);
            let state = SigningKeyState {
                current: stored,
                retiring,
                next_serial: serial + 1,
            };
            table.insert(project_id, serde_json::to_vec(&state)?.as_slice())?;
            jose::SigningKeypair::from_seed(kid, seed)
        };
        txn.commit()?;
        Ok(keypair)
    }

    /// Drop the project's signing key entirely (teardown), so a recreated same-slug project starts
    /// with a fresh keypair and any token still bearing an old kid fails closed (unknown kid).
    pub fn delete_signing_key(&self, project_id: &str) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(AUTH_SIGNING_KEYS)?;
            table.remove(project_id)?;
        }
        txn.commit()?;
        Ok(())
    }

    // -- jkbase-Auth issuer keys (P3; see [`IssuerKey`], P0-AUTH-3) --

    /// Count a project's issuer keys via a bounded range scan over the index.
    pub fn count_issuer_keys(&self, project_id: &str) -> Result<usize> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(AUTH_ISSUER_KEYS_BY_PROJECT)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        Ok(index.range(lo.as_str()..hi.as_str())?.count())
    }

    /// Mint an issuer key for `project_id`. Returns `(record, secret)` — the 256-bit `jkbk_`
    /// plaintext is exposed ONLY here (shown once); the record persists just its sha256 fingerprint
    /// ([R4]). Primary (keyed by fingerprint for an O(1) auth lookup) + per-project index written in
    /// one txn. Errs at the per-project cap.
    pub fn create_issuer_key(
        &self,
        project_id: &str,
        tenant_id: &str,
        label: &str,
    ) -> Result<(IssuerKey, String)> {
        let secret = auth::generate_issuer_key();
        let key = IssuerKey {
            key_id: auth::generate_issuer_key_id(),
            project_id: project_id.to_string(),
            tenant_id: tenant_id.to_string(),
            token_fingerprint: auth::token_fingerprint(&secret),
            label: label.to_string(),
            created_unix: auth::timestamp(),
        };
        let index_key = format!("{}:{}", project_id, key.key_id);
        let txn = self.db.begin_write()?;
        {
            let lo = format!("{project_id}:");
            let hi = format!("{project_id};");
            let mut index = txn.open_table(AUTH_ISSUER_KEYS_BY_PROJECT)?;
            let current = index.range(lo.as_str()..hi.as_str())?.count();
            if current >= Self::MAX_AUTH_ISSUER_KEYS_PER_PROJECT {
                return Err(anyhow::anyhow!(
                    "issuer key limit reached ({} per project)",
                    Self::MAX_AUTH_ISSUER_KEYS_PER_PROJECT
                ));
            }
            let mut primary = txn.open_table(AUTH_ISSUER_KEYS)?;
            if primary.get(key.token_fingerprint.as_str())?.is_some() {
                return Err(anyhow::anyhow!("issuer key collision; retry"));
            }
            let data = serde_json::to_vec(&key)?;
            primary.insert(key.token_fingerprint.as_str(), data.as_slice())?;
            index.insert(index_key.as_str(), key.token_fingerprint.as_bytes())?;
        }
        txn.commit()?;
        Ok((key, secret))
    }

    /// Resolve a presented `jkbk_` secret to its issuer-key record — the O(1) lookup the mint path
    /// performs (the primary is keyed by the secret's fingerprint, so the get IS the credential
    /// check). `None` if unknown/revoked. The caller then re-binds to the project's current owner
    /// (P0-AUTH-3) and cross-checks the path project id.
    pub fn lookup_issuer_key_by_secret(&self, secret: &str) -> Result<Option<IssuerKey>> {
        let fp = auth::token_fingerprint(secret);
        let txn = self.db.begin_read()?;
        let table = txn.open_table(AUTH_ISSUER_KEYS)?;
        match table.get(fp.as_str())? {
            Some(v) => Ok(Some(serde_json::from_slice(v.value())?)),
            None => Ok(None),
        }
    }

    /// List a project's issuer keys (console/CLI). Records carry only fingerprints — no secret to
    /// leak. Bounded range scan over the index.
    pub fn list_issuer_keys(&self, project_id: &str) -> Result<Vec<IssuerKey>> {
        let txn = self.db.begin_read()?;
        let index = txn.open_table(AUTH_ISSUER_KEYS_BY_PROJECT)?;
        let primary = txn.open_table(AUTH_ISSUER_KEYS)?;
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let mut out = Vec::new();
        for entry in index.range(lo.as_str()..hi.as_str())? {
            let (_k, v) = entry?;
            let fp = String::from_utf8_lossy(v.value()).into_owned();
            if let Some(rec) = primary.get(fp.as_str())? {
                out.push(serde_json::from_slice::<IssuerKey>(rec.value())?);
            }
        }
        out.sort_by_key(|k| k.created_unix);
        Ok(out)
    }

    /// Revoke one issuer key, scoped to `project_id` via the index compound key (a tenant can't
    /// revoke another project's key by guessing its id). Returns whether it existed for this project.
    pub fn delete_issuer_key(&self, project_id: &str, key_id: &str) -> Result<bool> {
        let index_key = format!("{project_id}:{key_id}");
        let txn = self.db.begin_write()?;
        let existed = {
            let mut index = txn.open_table(AUTH_ISSUER_KEYS_BY_PROJECT)?;
            match index.remove(index_key.as_str())? {
                Some(guard) => {
                    let fp = String::from_utf8_lossy(guard.value()).into_owned();
                    let mut primary = txn.open_table(AUTH_ISSUER_KEYS)?;
                    primary.remove(fp.as_str())?;
                    true
                }
                None => false,
            }
        };
        txn.commit()?;
        Ok(existed)
    }

    /// Revoke ALL of a project's issuer keys (teardown). Collect-then-delete (redb forbids mutating
    /// a table mid-iteration). Without this, a recreated same-slug project could inherit a prior
    /// tenant's issuer credential.
    pub fn delete_all_issuer_keys(&self, project_id: &str) -> Result<usize> {
        let lo = format!("{project_id}:");
        let hi = format!("{project_id};");
        let txn = self.db.begin_write()?;
        let mut removed = 0usize;
        {
            let mut index = txn.open_table(AUTH_ISSUER_KEYS_BY_PROJECT)?;
            let entries: Vec<(String, String)> = index
                .range(lo.as_str()..hi.as_str())?
                .filter_map(|e| e.ok())
                .map(|(k, v)| {
                    (
                        k.value().to_string(),
                        String::from_utf8_lossy(v.value()).into_owned(),
                    )
                })
                .collect();
            let mut primary = txn.open_table(AUTH_ISSUER_KEYS)?;
            for (index_key, fp) in entries {
                index.remove(index_key.as_str())?;
                if primary.remove(fp.as_str())?.is_some() {
                    removed += 1;
                }
            }
        }
        txn.commit()?;
        Ok(removed)
    }
}
