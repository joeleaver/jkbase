//! Managed mail, control-plane side (docs/managed-mail-design.md). M1: DKIM key material
//! ([`dkim`]), the guarded DNS model for jkbase's own records under `m.{domain}` ([`dns`]), and
//! the reconciler that makes the DNS provider match the control store ([`reconcile`]). The
//! sending/receiving process (`jkbase-mail`) is M2/M4 and never links any of this: it holds no
//! DNS credential and no DKIM private key (P0-MAIL-8).

pub mod attest;
pub mod client_setup;
pub mod dkim;
pub mod dns;
pub mod edge;
pub mod inbound;
pub mod export_notice;
mod letter_notice_text;
pub mod letter_notices;
pub mod edge_marketing;
mod deliver_body;
mod letter_ids;
pub mod mailbox_deliver;
pub mod mailbox_notices;
mod mailbox_places;
mod mailbox_inbound;
pub mod peer;
pub mod policy;
pub mod provision;
mod provision_personal;
pub mod reconcile;
pub mod release;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_provision;
#[cfg(test)]
mod tests_provision_personal;
