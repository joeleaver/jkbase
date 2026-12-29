//! The slow tier's remote side (docs/cold-storage-tier-design.md, "Customer objects:
//! `SegmentStore`", "Deletion", "If something goes wrong"): the provider copies a project's
//! slow objects move to, and everything that touches them.
//!
//! - [`mover`]: seals a slow object's local segments and writes them to every configured copy,
//!   then swaps the manifest. The local copy stays until a backup names the move and every
//!   copy has read back whole ([`release::release_confirmed`]).
//! - [`reader::RemoteSegments`]: the engine's `RemoteReader`. Fetches the chunks a range needs,
//!   in bounded windows, checks and decrypts them, and falls over to the next copy.
//! - [`drainer`]: deletes remote garbage (a live project's index rows, and the control store's
//!   queue for deleted projects), every version of each copy.
//! - [`provider_check`]: a daily comparison of each copy's bucket with every index. Unknown old
//!   objects are queued for deletion; missing ones are reported, and put back on their local
//!   segments while those still exist. Index rows are never deleted for a missing copy.
//!
//! **Remote names: `seg/<object_id>`**, where `object_id` is the copy's own random 128-bit
//! [`jkbase_seal::ObjectId`] in lower-case hex: the HKDF input of its key and the AAD of every
//! chunk. Each copy is sealed under its own id, so two copies (when configured) are unrelated
//! ciphertext.
//! No project id appears. Project ids are slugs of names tenants chose, so a name would reach
//! the provider, and a slug comes back after a delete. A segment id would not do either: it is
//! time-based, so a provider could date it, and it is unique only on this host. The control
//! store's delete queue already names a copy by its `object_id` (`slow::handover`), so a name
//! is derived the same way everywhere ([`remote_key`]).
//!
//! **Threat model.** Providers are untrusted for confidentiality and integrity. They hold only
//! ciphertext. A swapped, cut or altered object fails authentication and is read from the
//! other copy, never served. Every byte a provider sends is bounded (`jkbase-s3`), and a read
//! buffers at most one window. Tenants never name anything here: object ids, targets and keys
//! are host-minted. A copy's name is still checked to be exactly 32 hex characters before it
//! becomes a key, so a damaged row can't name something else in the bucket. Each target's
//! `seg/` prefix must belong to this host alone: the provider check deletes what no index
//! names there.
//!
//! **Wiring.** `--slow-tier-config` ([`config::load`]) turns the tier on at boot
//! (`boot::slow_tier`): the object-store service installs a [`reader::RemoteSegments`] in every
//! project store, and [`runner`] runs the passes on timers. Unset, none of this exists.

pub mod config;
pub(crate) mod drainer;
pub(crate) mod idle_io;
pub mod keys;
pub mod mover;
pub mod provider_check;
pub mod reader;
pub(crate) mod release;
pub mod runner;
pub(crate) mod seal_temp;
pub mod stats;
pub(crate) mod versions;

#[cfg(any(test, feature = "test-support"))]
pub mod fake_s3;
#[cfg(test)]
pub(crate) mod tests;

/// Prefix of every slow-tier object at a target.
pub(crate) const SEG_PREFIX: &str = "seg/";

/// The provider key of the copy named `object_id`, or `None` if it isn't one we mint
/// (lower-case hex, 32 characters).
pub fn remote_key(object_id: &str) -> Option<String> {
    is_object_id(object_id).then(|| format!("{SEG_PREFIX}{object_id}"))
}

/// The copy name in a provider key, if the key is one we write.
pub(crate) fn object_id_of(key: &str) -> Option<&str> {
    key.strip_prefix(SEG_PREFIX).filter(|id| is_object_id(id))
}

fn is_object_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod key_tests {
    use super::*;

    #[test]
    fn only_minted_names_become_keys() {
        let id = jkbase_seal::ObjectId::random().to_hex();
        assert_eq!(remote_key(&id), Some(format!("seg/{id}")));
        assert_eq!(object_id_of(&format!("seg/{id}")), Some(id.as_str()));
        for bad in [
            "",
            "../x",
            "ABCDEF0123456789ABCDEF0123456789",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789abcdef/123456789abcdef",
        ] {
            assert_eq!(remote_key(bad), None, "{bad:?}");
            assert_eq!(object_id_of(&format!("seg/{bad}")), None, "{bad:?}");
        }
        assert_eq!(object_id_of(&id), None, "no prefix");
    }
}
