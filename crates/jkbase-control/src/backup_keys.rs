//! The off-host backup keys, loaded once at boot from `--backup-config` and shared by every
//! part of the server that seals for off-host copies: the backup job and the slow-tier mover.
//!
//! It lives here, not in the server, only because [`crate::api::AppState`] carries it. One
//! `Arc` is handed out, so the host key exists once in memory: never cloned, never printed
//! (`HostKey` has neither `Clone` nor a revealing `Debug`, and this type adds neither).

use jkbase_seal::{HostKey, Recipient};

pub struct BackupKeys {
    /// Wraps and unwraps each project's data key for daily use. Dies with the host.
    pub host_key: HostKey,
    /// The recovery key's public half: every new data key is also wrapped to it, which is what
    /// survives the host.
    pub recovery: Recipient,
}
