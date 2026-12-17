//! jkbase's off-host backup format and its transport. Design:
//! `docs/cold-storage-tier-design.md`, "Backups".
//!
//! - [`names`]: every remote name is a random id under a one-letter prefix (the control store
//!   alone has a fixed, findable name), so a listing reveals no customer.
//! - [`record`]: copy records and retire notes, age envelopes to the keeper and the recovery
//!   key, naming exact file versions and the one key per file.
//! - [`transfer`]: seal-and-send (zstd then [`jkbase_seal`]) and fetch-and-verify.
//!
//! What to back up, when, and the keeper's rules live with their callers; this crate is the
//! format both sides (and a hand restore) agree on.

mod digest_io;
mod error;
pub mod names;
pub mod record;
mod serde_hex;
pub mod transfer;

pub use error::{Error, Result};
pub use names::ItemId;
pub use record::{CopyRecord, FileRef, FileRole, ItemKind, RetireNote};
pub use transfer::{Sender, fetch_control_store, fetch_envelope, fetch_file};
