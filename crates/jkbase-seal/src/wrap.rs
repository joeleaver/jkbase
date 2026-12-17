//! The two wrappings of a project's [`DataKey`], both bound to *which* key of *which*
//! project they hold ([`KeyContext`]), so a wrapped key copied onto another project's row,
//! or another generation's, fails to unwrap instead of silently encrypting with the wrong key.
//!
//! - **Host** ([`for_host`] / [`from_host`]): XChaCha20-Poly1305 under the [`HostKey`], random
//!   192-bit nonce. Daily use; dies with the host.
//! - **Recovery** ([`for_recovery`] / [`from_recovery`]): an age envelope to the recovery key.
//!   Only the offline recovery identity opens it, so it survives losing the host.

use crate::envelope::{self, Identity, Recipient};
use crate::{DataKey, DataKeyId, HostKey, Result, SealError};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use rand_core::{OsRng, RngCore};
use zeroize::Zeroizing;

const HOST_WRAP_VERSION: u8 = 1;
const HOST_WRAP_LEN: usize = 1 + 24 + 32 + 16;
const HOST_AAD_PREFIX: &[u8] = b"jkbase-seal/v1/host-wrap\0";
const RECOVERY_MAGIC: &[u8] = b"jkbase-seal/v1/recovery-wrap\0";

/// What a wrapped key is: project `project_id`'s data key generation `key_id`.
#[derive(Debug, Clone, Copy)]
pub struct KeyContext<'a> {
    pub project_id: &'a str,
    pub key_id: &'a DataKeyId,
}

impl KeyContext<'_> {
    fn bytes(&self) -> Vec<u8> {
        let mut b = b"project-data-key\0".to_vec();
        b.extend_from_slice(self.project_id.as_bytes());
        b.push(0);
        b.extend_from_slice(self.key_id.to_hex().as_bytes());
        b
    }
}

/// Wrap `key` under the host key.
pub fn for_host(host: &HostKey, key: &DataKey, ctx: KeyContext<'_>) -> Vec<u8> {
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let aad = [HOST_AAD_PREFIX, &ctx.bytes()].concat();
    let ct = XChaCha20Poly1305::new(Key::from_slice(host.bytes()))
        .encrypt(
            XNonce::from_slice(&nonce),
            Payload {
                msg: key.bytes(),
                aad: &aad,
            },
        )
        .expect("a 32-byte message always seals");
    let mut out = Vec::with_capacity(HOST_WRAP_LEN);
    out.push(HOST_WRAP_VERSION);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    out
}

/// Unwrap a [`for_host`] blob, checking it is `ctx`'s key.
pub fn from_host(host: &HostKey, wrapped: &[u8], ctx: KeyContext<'_>) -> Result<DataKey> {
    if wrapped.len() != HOST_WRAP_LEN || wrapped[0] != HOST_WRAP_VERSION {
        return Err(SealError::Malformed("not a host-wrapped key".into()));
    }
    let aad = [HOST_AAD_PREFIX, &ctx.bytes()].concat();
    let pt = Zeroizing::new(
        XChaCha20Poly1305::new(Key::from_slice(host.bytes()))
            .decrypt(
                XNonce::from_slice(&wrapped[1..25]),
                Payload {
                    msg: &wrapped[25..],
                    aad: &aad,
                },
            )
            .map_err(|_| SealError::Auth)?,
    );
    let mut k = [0u8; 32];
    k.copy_from_slice(&pt);
    Ok(DataKey::from_bytes(k))
}

fn recovery_plaintext(key: &DataKey, ctx: KeyContext<'_>) -> Zeroizing<Vec<u8>> {
    let c = ctx.bytes();
    let mut p = Zeroizing::new(Vec::with_capacity(RECOVERY_MAGIC.len() + 4 + c.len() + 32));
    p.extend_from_slice(RECOVERY_MAGIC);
    p.extend_from_slice(&(c.len() as u32).to_be_bytes());
    p.extend_from_slice(&c);
    p.extend_from_slice(key.bytes());
    p
}

/// Wrap `key` to the recovery public key (an age envelope).
pub fn for_recovery(recovery: &Recipient, key: &DataKey, ctx: KeyContext<'_>) -> Result<Vec<u8>> {
    envelope::seal(&[recovery], &recovery_plaintext(key, ctx))
}

/// Unwrap a [`for_recovery`] blob with the recovery identity, checking it is `ctx`'s key.
pub fn from_recovery(identity: &Identity, wrapped: &[u8], ctx: KeyContext<'_>) -> Result<DataKey> {
    let p = envelope::open(identity, wrapped)?;
    let body = p
        .strip_prefix(RECOVERY_MAGIC)
        .filter(|b| b.len() >= 4 + 32)
        .ok_or_else(|| SealError::Malformed("not a recovery-wrapped key".into()))?;
    let (framed_ctx, key) = body.split_at(body.len() - 32);
    let c = ctx.bytes();
    if framed_ctx[..4] != (c.len() as u32).to_be_bytes() || framed_ctx[4..] != c[..] {
        // Decrypted fine, but it is another project's (or generation's) key.
        return Err(SealError::Auth);
    }
    let mut k = [0u8; 32];
    k.copy_from_slice(key);
    Ok(DataKey::from_bytes(k))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectId;

    fn same(a: &DataKey, b: &DataKey) -> bool {
        let id = ObjectId::from_bytes([0; 16]);
        a.object_key(&id) == b.object_key(&id)
    }

    #[test]
    fn host_wrap_round_trips_and_is_bound_to_its_context() {
        let host = HostKey::generate();
        let key = DataKey::generate();
        let (k1, k2) = (DataKeyId::random(), DataKeyId::random());
        let ctx = KeyContext {
            project_id: "alpha",
            key_id: &k1,
        };
        let w = for_host(&host, &key, ctx);
        assert_eq!(w.len(), HOST_WRAP_LEN);
        assert!(same(&from_host(&host, &w, ctx).unwrap(), &key));
        assert_ne!(w, for_host(&host, &key, ctx), "fresh nonce each time");
        for bad in [
            KeyContext {
                project_id: "beta",
                key_id: &k1,
            },
            KeyContext {
                project_id: "alpha",
                key_id: &k2,
            },
            // Prefix confusion: "alph" + "a\0…" must not equal "alpha" + "\0…".
            KeyContext {
                project_id: "alph",
                key_id: &k1,
            },
        ] {
            assert!(matches!(from_host(&host, &w, bad), Err(SealError::Auth)));
        }
        assert!(matches!(
            from_host(&HostKey::generate(), &w, ctx),
            Err(SealError::Auth)
        ));
        assert!(from_host(&host, &w[1..], ctx).is_err());
    }

    #[test]
    fn recovery_wrap_round_trips_and_is_bound_to_its_context() {
        let rec = Identity::generate();
        let key = DataKey::generate();
        let k1 = DataKeyId::random();
        let ctx = KeyContext {
            project_id: "alpha",
            key_id: &k1,
        };
        let w = for_recovery(&rec.to_public(), &key, ctx).unwrap();
        assert!(same(&from_recovery(&rec, &w, ctx).unwrap(), &key));
        let other = KeyContext {
            project_id: "beta",
            key_id: &k1,
        };
        assert!(matches!(
            from_recovery(&rec, &w, other),
            Err(SealError::Auth)
        ));
        assert!(matches!(
            from_recovery(&Identity::generate(), &w, ctx),
            Err(SealError::Auth)
        ));
    }
}
