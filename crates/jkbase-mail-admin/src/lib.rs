//! What the host asks of a project's mail server (docs/managed-mailboxes-design.md §8.2), and how
//! it brings that server in line with the host's own tables (§8.1); and how a letter gets into a
//! mailbox (§5.1), all of a mailbox out of it (§8.5), and what waited in a restored queue (§7).
//!
//! **The guest is hostile.** Every answer is bounded in size and time and parsed into fixed types;
//! an id it gave is checked before it goes into a request; nothing it says is quoted, for it knows
//! the secret and could say it back (P0-MBX-7). What it says decides about its own project alone.
//!
//! No infrastructure here: the caller opens the connections ([`Dial`]) and vouches for where they
//! lead. So the test against the real program runs the very code the server does.

mod client;
pub mod export;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
mod holds;
mod in_use;
mod lmtp;
mod mark;
mod ops;
mod passwords;
mod probe;
mod queue;
mod reconcile;
mod renew;
#[cfg(test)]
mod tests;

pub use client::{Client, Dial, Error};
pub use holds::{Holds, holds};
pub use in_use::{InUse, in_use};
pub use lmtp::{
    AtOnce, BrokenOff, Delivery, Envelope, HDR_SENT_TO, Letter, Pieces, Step, Unsendable, deliver,
    deliver_pieces,
};
pub use passwords::{EXPORT_LIFE, NewPassword, add_export_password, add_password, remove_password};
pub use probe::{clear_probe, probe_arrived, remake_probe};
pub use queue::{
    AllMailboxes, Cancelled, OutsideLetter, QUEUE_PORTION, cancel_outside, clear_parked,
};
pub use reconcile::{Access, Report, Usage, Wanted, missing, reconcile, vm_quota};
pub use renew::renew_inside;
