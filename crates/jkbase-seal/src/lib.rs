//! `jkbase-seal` — the encryption for every byte jkbase sends off the host: nightly backups
//! today, the customer slow tier next. One format, one key hierarchy, shared by the server's
//! backup path, the keeper, and the hand-restore tool so none can diverge.
//! Design: `docs/cold-storage-tier-design.md`, "Encryption and keys".
//!
//! **Key hierarchy.**
//! - Each project has one random 256-bit [`DataKey`]. It never leaves the host unwrapped.
//! - Each remote object has a random [`ObjectId`]; its [`ObjectKey`] is
//!   `HKDF-SHA256(DataKey, ObjectId)`. A copy record carries per-file `ObjectKey`s, never the
//!   `DataKey`, so a leaked record opens only the files it names.
//! - A `DataKey` is stored **wrapped twice** ([`wrap`]): by the [`HostKey`] (a root-only file,
//!   for daily use) and to the **recovery key**, an age post-quantum key whose private half is never
//!   on the server. Losing the host loses only the first wrapping.
//! - Small metadata (copy records, retire notes) and the control-store backup are age
//!   envelopes ([`envelope`]) to the keeper's and the recovery key's public halves.
//!
//! **Format** ([`stream`], [`layout`]): age's STREAM construction — ChaCha20-Poly1305 over
//! 64 KiB plaintext chunks, nonce = 11-byte big-endian chunk counter ‖ last-chunk flag —
//! with the 24-byte header (magic, version, inner encoding, object id) as every chunk's AAD.
//! So a provider can't swap objects (the id is in the key *and* the AAD), reorder chunks (the
//! counter), or cut a file short (the last flag): any of these is an error, never bad bytes.
//! Chunks are fixed-size, so a ranged read fetches and checks only the chunks it needs.
//!
//! **What this does not protect against:** us. We hold the keys; a customer who wants secrecy
//! from jkbase encrypts before uploading.

pub mod envelope;
mod error;
mod fsio;
pub mod keys;
pub mod layout;
pub mod stream;
pub mod wrap;

pub use envelope::{Identity, Recipient};
pub use error::{Result, SealError};
pub use fsio::{read_private_file, write_new};
pub use keys::{DataKey, DataKeyId, HostKey, ObjectId, ObjectKey};
pub use layout::{ChunkSpan, open_span, plain_len, sealed_len, sealed_range};
pub use stream::{Encoding, SealedInfo, open, open_file, seal, seal_file};
