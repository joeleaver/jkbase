//! jkbase's off-host backup format and its transport. Design:
//! `docs/cold-storage-tier-design.md`, "Backups".
//!
//! - [`names`]: every remote name is a random id under a one-letter prefix (the control store
//!   alone has a fixed, findable name), so a listing reveals no customer.
//! - [`record`]: copy records and retire notes, age envelopes to the keeper and the recovery
//!   key, naming exact file versions and the one key per file.
//! - [`part_list`]: sealed lists of parts, so a copy can name millions of segments.
//! - [`report`]: what the keeper tells the server, signed.
//! - [`transfer`]: seal-and-send (zstd then [`jkbase_seal`]) and fetch-and-verify.
//!
//! What to back up, when, and the keeper's rules live with their callers; this crate is the
//! format both sides (and a hand restore) agree on.

mod digest_io;
mod error;
#[cfg(test)]
mod fake_s3;
mod listing_check;
pub mod names;
pub mod part_list;
pub mod record;
pub mod report;
mod serde_hex;
mod sparse;
#[cfg(test)]
mod testutil;
pub mod transfer;

pub use error::{Error, Result};
pub use names::{ItemId, OwnerId};
pub use part_list::fetch_part_list;
pub use record::{CopyRecord, CopySchedule, FileRef, FileRole, ItemKind, RetireNote};
pub use sparse::fetch_disk_image;
pub use transfer::{
    SealedFile, Sender, fetch_control_store, fetch_envelope, fetch_file, verify_file,
};
