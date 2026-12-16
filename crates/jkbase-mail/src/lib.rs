//! `jkbase-mail`: the managed-mail edge (docs/managed-mail-design.md §3, D4).
//!
//! A separate, sandboxed host process. It takes untrusted input — tenant sends on the HTTP API
//! (`mail.{domain}/v1/send`) and SES events pulled from its own queue ([`events`]) — and holds no
//! store, no DKIM private key and no DNS credential. Every policy decision is the server's, asked
//! over the local socket ([`policy`]); this process parses strictly ([`message`]), spools durably
//! before it answers `202` ([`spool`], P0-MAIL-5), hands messages to the [`backend`], and
//! authenticates provider events before reporting them ([`sns`], P0-MAIL-9).

pub mod api;
pub mod backend;
pub mod events;
pub mod marketing;
pub mod message;
pub mod policy;
pub mod sns;
pub mod spool;
pub mod worker;

/// `n` random bytes from the OS, as lowercase hex: message ids and capture ids.
pub(crate) fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("the OS RNG is available");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Wall-clock unix seconds.
pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
