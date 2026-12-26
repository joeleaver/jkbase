//! Managed mail (M3): who is sending. An API send names its project with a `jkmk_` key; a
//! submission on the host gateway (`172.16.0.1:587`) names it with the tenant VM's source address
//! (D5), which the per-TAP ebtables source guard pins to that VM, so it can't be forged. The
//! address is never the edge's word: the server reads it from the accepted socket the edge
//! passes over (`crate::mail::attest`), and `authorize` gets it from a ticket in the server's own
//! book ([`GatewayPeer`]).
//!
//! Both questions are answered here and nowhere else: [`Store::mail_gateway_sender`] for the
//! attestation (admission before the banner, and each message's ticket), and `send_principal_in`
//! inside `authorize_mail_send`'s transaction, which resolves the address again (a VM can be
//! replaced and its address reused between the two) and must name the ticket's **allocation**:
//! the same project, holding the address since the same moment (`VmAllocation::held_since`), so
//! a ticket outlives neither the VM nor the address it was issued for, even if the same project
//! takes the address again.
//!
//! **The VM's role decides the gate.** A project's app VM sends the app's mail, through
//! `authorize_mail_send`; its mail VM sends letters, on `personal`, through
//! [`Store::authorize_letter`] (`mail_personal.rs`). Each gate refuses the other's VM, and nothing
//! a VM or the edge says moves one across. A dedicated DB VM's allocation (`<p>.db`) and anything
//! that isn't a real project's id with a role's suffix name nobody.

use super::mail_sends::decode;
use super::*;
use jkbase_common::mail_edge::{AuthorizeRequest, AuthorizeResponse, Refusal, RefusalCode};
use jkbase_common::vm_role::{VmRole, split_vm_id};
use std::net::IpAddr;

/// The `key_id` a gateway submission without `AUTH` records in the send ledger (it has no key).
pub const GATEWAY_KEY_ID: &str = "smtp";

/// The project and role of a VM that may submit mail, from its allocation's id. What is left of
/// the id without the role's suffix must be a real project id, which has no `.`.
fn submitting_vm(id: &str) -> Option<(&str, VmRole)> {
    let (project, role) = split_vm_id(id);
    match role {
        VmRole::App | VmRole::Mail => {}
        VmRole::Db => return None,
    }
    let real = !project.is_empty()
        && project
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    real.then_some((project, role))
}

/// A submission peer the server attested itself: the address read from the accepted socket, and
/// the allocation that held it then. Only `crate::mail::attest` makes one, from its ticket book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayPeer {
    pub ip: IpAddr,
    pub owner: GatewayOwner,
}

/// Whose VM holds an address on this host: the project, which of its VMs, and since when its
/// allocation has held the address (`VmAllocation::held_since`), which tells one holding from the
/// next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayOwner {
    pub tenant_id: String,
    pub project_id: String,
    /// The app VM or the mail VM; never another.
    pub role: VmRole,
    pub held_since: Option<crate::host_clock::HeldSince>,
}

/// Whose submitting VM holds `ip` on this host, if any.
fn gateway_owner_in(
    allocs: &impl ReadableTable<&'static str, &'static [u8]>,
    projects: &impl ReadableTable<&'static str, &'static [u8]>,
    ip: IpAddr,
    host_id: &str,
) -> Result<Option<GatewayOwner>> {
    // The shared source-address rule ([`project_for_ip_in`]): every allocation on this host holding
    // the address, not the first. A stale row beside the live one (a crash between free and reuse)
    // would otherwise pick whichever sorts first; mail spends a tenant's reputation and caps, so an
    // address two rows claim names nobody.
    let mut rows = Vec::new();
    for entry in allocs.iter()? {
        let (_k, v) = entry?;
        rows.push(decode::<VmAllocation>(v.value())?);
    }
    let Some(alloc) = alloc_for_ip_in(&rows, ip, host_id) else {
        return Ok(None);
    };
    let Some((project_id, role)) = submitting_vm(&alloc.project_id) else {
        return Ok(None);
    };
    let Some(p) = projects.get(project_id)? else {
        return Ok(None);
    };
    let tenant = decode::<Project>(p.value())?.tenant_id;
    Ok(tenant.map(|tenant_id| GatewayOwner {
        tenant_id,
        project_id: project_id.to_string(),
        role,
        held_since: alloc.held_since.clone(),
    }))
}

/// Who an authorized send is for: the ledger's tenant, project and key id.
pub(super) struct Principal {
    pub tenant_id: String,
    pub project_id: String,
    pub key_id: String,
}

pub(super) fn unauthorized(message: &str) -> AuthorizeResponse {
    AuthorizeResponse::Refused(Refusal {
        code: RefusalCode::Unauthorized,
        message: message.into(),
    })
}

impl Store {
    /// Who submits from `ip` on the gateway, if they can send **right now**: an app VM of a
    /// project on this host whose outbound is approved, provisioned and unpaused, and which isn't
    /// blocked for bandwidth (the terms [`Store::mail_key_sender`] gives a key); or a project's
    /// mail VM, whether it can send or not. Its server keeps a letter and tries again, or tells
    /// the writer why not, so it must hear the gate's own answer, a pause apart from a refusal;
    /// what it can cost meanwhile is its own share. One read transaction. `ip` must be one the
    /// server read from the socket (`crate::mail::attest`).
    /// Only admission: `authorize_mail_send` resolves the address again.
    pub fn mail_gateway_sender(&self, ip: IpAddr, host_id: &str) -> Result<Option<GatewayOwner>> {
        self.gateway_lookup(ip, host_id, true)
    }

    /// Whose VM holds `ip` on this host, sendable or not: what a message's ticket names, so
    /// that `authorize` can say why a project can't send (paused, not approved) rather than
    /// refusing it as nobody.
    pub fn mail_gateway_owner(&self, ip: IpAddr, host_id: &str) -> Result<Option<GatewayOwner>> {
        self.gateway_lookup(ip, host_id, false)
    }

    fn gateway_lookup(
        &self,
        ip: IpAddr,
        host_id: &str,
        sendable: bool,
    ) -> Result<Option<GatewayOwner>> {
        let txn = self.db.begin_read()?;
        let owner = gateway_owner_in(
            &txn.open_table(VM_ALLOCATIONS)?,
            &txn.open_table(PROJECTS)?,
            ip,
            host_id,
        )?;
        let Some(owner) = owner else {
            return Ok(None);
        };
        let named = match owner.role {
            VmRole::App => {
                !sendable || Self::can_send_now_in(&txn, &owner.tenant_id, &owner.project_id)?
            }
            VmRole::Mail => true,
            VmRole::Db => false,
        };
        Ok(named.then_some(owner))
    }

    /// Who holds the attested peer's address in this transaction, if that is still who the ticket
    /// was issued to. `Err` is the refusal to answer.
    pub(super) fn peer_in(
        txn: &redb::WriteTransaction,
        peer: &GatewayPeer,
        host_id: &str,
    ) -> Result<std::result::Result<GatewayOwner, AuthorizeResponse>> {
        let owner = gateway_owner_in(
            &txn.open_table(VM_ALLOCATIONS)?,
            &txn.open_table(PROJECTS)?,
            peer.ip,
            host_id,
        )?;
        Ok(match owner {
            None => Err(unauthorized(
                "mail submission is open only to a project's app VM and mail VM",
            )),
            // The address changed hands since the attestation (another project, or the same one
            // allocated anew): whoever holds it now didn't connect.
            Some(o) if o != peer.owner => Err(unauthorized(
                "this VM's address changed hands during the session; reconnect",
            )),
            Some(o) => Ok(o),
        })
    }

    /// The gate's step 1: the sender, from the key (API) or the attested peer (gateway, where a
    /// key is optional and must then be the same project's). `Err` is the refusal to answer.
    pub(super) fn send_principal_in(
        txn: &redb::WriteTransaction,
        req: &AuthorizeRequest,
        gateway: Option<&GatewayPeer>,
        host_id: &str,
    ) -> Result<std::result::Result<Principal, AuthorizeResponse>> {
        let key = match req.key_secret.as_deref() {
            None => None,
            Some(secret) => {
                let fp = auth::token_fingerprint(secret);
                let key: Option<MailKey> = match txn.open_table(MAIL_KEYS)?.get(fp.as_str())? {
                    Some(v) => Some(decode(v.value())?),
                    None => None,
                };
                // The key, re-bound to the project's current owner.
                let live = match key.filter(|k| k.verify_secret(secret)) {
                    Some(k) if Self::project_owned_in(txn, &k.project_id, &k.tenant_id)? => Some(k),
                    _ => None,
                };
                let Some(k) = live else {
                    return Ok(Err(unauthorized("unknown or revoked mail key")));
                };
                Some(k)
            }
        };
        let Some(peer) = gateway else {
            return Ok(match key {
                Some(k) => Ok(Principal {
                    tenant_id: k.tenant_id,
                    project_id: k.project_id,
                    key_id: k.key_id,
                }),
                None => Err(unauthorized("a send needs a mail key")),
            });
        };
        let GatewayOwner {
            tenant_id,
            project_id,
            role,
            ..
        } = match Self::peer_in(txn, peer, host_id)? {
            Ok(o) => o,
            Err(refusal) => return Ok(Err(refusal)),
        };
        match role {
            VmRole::App => {}
            // Letters have a gate of their own; the app's streams are never a mail VM's.
            VmRole::Mail | VmRole::Db => {
                return Ok(Err(unauthorized("a project's mail VM sends letters only")));
            }
        }
        let key_id = match key {
            None => GATEWAY_KEY_ID.to_string(),
            Some(k) if k.project_id == project_id && k.tenant_id == tenant_id => k.key_id,
            // D5: a key from project A can't send as B, even inside B's VM (and B's VM can't
            // borrow A's key to send as A).
            Some(_) => {
                return Ok(Err(unauthorized(
                    "the mail key belongs to another project than this VM's",
                )));
            }
        };
        Ok(Ok(Principal {
            tenant_id,
            project_id,
            key_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_projects_app_and_mail_vms_submit() {
        assert_eq!(submitting_vm("acme-2"), Some(("acme-2", VmRole::App)));
        assert_eq!(submitting_vm("acme.mail"), Some(("acme", VmRole::Mail)));
        assert_eq!(
            submitting_vm("acme-mail"),
            Some(("acme-mail", VmRole::App)),
            "an app that is named like one"
        );
        for bad in [
            "acme.db",
            "",
            ".mail",
            "Acme",
            "a_b",
            "a/b",
            "a.db.mail",
            "a.mail.mail",
            "A.mail",
            "a.mail.db",
            "a.mail ",
        ] {
            assert_eq!(submitting_vm(bad), None, "{bad}");
        }
    }
}
