//! `jkbase-server restore-disk`: put an app's data disk, or its mail disk, back from its off-host copy, by hand, with
//! the server stopped. Procedure: `docs/restore-control.md`.
//!
//! 1. **Choose** ([`choose`]) the copy from the catalogue, which says whose disk it is of.
//! 2. **Fetch** it into staging, checked against hashes that lead back to the catalogue
//!    ([`super::restore::fetch`]), and only if there is room for the whole disk.
//! 3. **Place** ([`place`]) it under the disk's name, with a mark beside it that says so ([`mark`]).
//!    What is kept there of a disk it replaces is of one generation of the project ([`owner`]).
//!
//! With `--mail`, the disk is that of the project's mail server ([`mail`]). **Without it, mail decides nothing:**
//! what is missing of it is looked up and said once, when all is done with the apps' disks ([`mail_left`]).
//!
//! A tenant's guest made every byte of it: the host never mounts it nor looks into it. What a freeze
//! in the middle of its work left undone, the guest's own journal puts right at the first boot.
//!
//! The control store stays open throughout: its lock is what proves that no server runs. VMs may
//! all the same, as they outlive their server, so a disk that a loop is on is never touched. With
//! `--replace` the disk's own VM is ended first ([`free`], [`free::Holders`]), and no other's.

pub(super) mod choose;
pub mod cli;
pub mod free;
pub mod mail;
mod mail_left;
pub(crate) mod mark;
pub mod owner;
mod place;
mod say;
// Without the tests here, only what the server's on-box ones take of it is used.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code))]
pub mod rig;
#[cfg(test)]
mod tests;
