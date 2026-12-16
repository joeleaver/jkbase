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
//! takes the address again. Only a project's **app VM** submits: a dedicated DB
//! VM's allocation (`<p>.db`) and any other rendered sibling id are refused, since only a real
//! project id (`[a-z0-9-]`, never a `.`) resolves.

use super::mail_sends::decode;
use super::*;
use jkbase_common::mail_edge::{AuthorizeRequest, AuthorizeResponse, Refusal, RefusalCode};
use std::net::IpAddr;

/// The `key_id` a gateway submission without `AUTH` records in the send ledger (it has no key).
pub const GATEWAY_KEY_ID: &str = "smtp";

/// A real project id: what an app VM's allocation carries. A rendered sibling id (`<p>.db`) has
/// a `.`, which no project id may contain, so it never passes.
fn is_app_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A submission peer the server attested itself: the address read from the accepted socket, and
/// the allocation that held it then. Only `crate::mail::attest` makes one, from its ticket book.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayPeer {
    pub ip: IpAddr,
    pub owner: GatewayOwner,
}

/// Whose app VM holds an address on this host: the project, and since when its allocation has held
/// the address (`VmAllocation::held_since`), which tells one holding from the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayOwner {
    pub tenant_id: String,
    pub project_id: String,
    pub held_since: Option<crate::host_clock::HeldSince>,
}

/// Whose app VM holds `ip` on this host, if any.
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
    if !is_app_vm_id(&alloc.project_id) {
        return Ok(None);
    }
    let Some(p) = projects.get(alloc.project_id.as_str())? else {
        return Ok(None);
    };
    let tenant = decode::<Project>(p.value())?.tenant_id;
    Ok(tenant.map(|tenant_id| GatewayOwner {
        tenant_id,
        project_id: alloc.project_id.clone(),
        held_since: alloc.held_since.clone(),
    }))
}

/// Who an authorized send is for: the ledger's tenant, project and key id.
pub(super) struct Principal {
    pub tenant_id: String,
    pub project_id: String,
    pub key_id: String,
}

fn unauthorized(message: &str) -> AuthorizeResponse {
    AuthorizeResponse::Refused(Refusal {
        code: RefusalCode::Unauthorized,
        message: message.into(),
    })
}

impl Store {
    /// Who submits from `ip` on the gateway, if they can send **right now**: an app VM of a
    /// project on this host whose outbound is approved, provisioned and unpaused, and which isn't
    /// blocked for bandwidth (the terms [`Store::mail_key_sender`] gives a key). One read
    /// transaction. `ip` must be one the server read from the socket (`crate::mail::attest`).
    /// Only admission: `authorize_mail_send` resolves the address again.
    pub fn mail_gateway_sender(&self, ip: IpAddr, host_id: &str) -> Result<Option<GatewayOwner>> {
        self.gateway_lookup(ip, host_id, true)
    }

    /// Whose app VM holds `ip` on this host, sendable or not: what a message's ticket names, so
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
        if sendable && !Self::can_send_now_in(&txn, &owner.tenant_id, &owner.project_id)? {
            return Ok(None);
        }
        Ok(Some(owner))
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
        let owner = gateway_owner_in(
            &txn.open_table(VM_ALLOCATIONS)?,
            &txn.open_table(PROJECTS)?,
            peer.ip,
            host_id,
        )?;
        let Some(owner) = owner else {
            return Ok(Err(unauthorized(
                "mail submission is open only to a project's app VM",
            )));
        };
        // The address changed hands since the attestation (another project, or the same one
        // allocated anew): whoever holds it now didn't connect.
        if owner != peer.owner {
            return Ok(Err(unauthorized(
                "this VM's address changed hands during the session; reconnect",
            )));
        }
        let GatewayOwner {
            tenant_id,
            project_id,
            ..
        } = owner;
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
    fn only_real_project_ids_are_app_vms() {
        assert!(is_app_vm_id("acme-web-2"));
        for bad in ["acme.db", "acme.mail", "", "Acme", "a_b", "a/b"] {
            assert!(!is_app_vm_id(bad), "{bad}");
        }
    }
}
