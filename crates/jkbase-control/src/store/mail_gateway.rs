//! Managed mail (M3): who is sending. An API send names its project with a `jkmk_` key; a
//! submission on the host gateway (`172.16.0.1:587`) names it with the tenant VM's source address
//! (D5), which the per-TAP ebtables source guard pins to that VM, so it can't be forged.
//!
//! Both questions are answered here and nowhere else: [`Store::mail_gateway_sender`] for the
//! edge's admission check before its banner, and `send_principal_in` inside
//! `authorize_mail_send`'s transaction, which resolves the address again (a VM can be replaced
//! and its address reused between the two). Only a project's **app VM** submits: a dedicated DB
//! VM's allocation (`<p>.db`) and any other rendered sibling id are refused, since only a real
//! project id (`[a-z0-9-]`, never a `.`) resolves.

use super::mail_sends::decode;
use super::*;
use jkbase_common::mail_edge::{AuthorizeRequest, AuthorizeResponse, Refusal, RefusalCode};
use std::net::IpAddr;

/// The `key_id` a gateway submission without `AUTH` records in the send ledger (it has no key).
pub const GATEWAY_KEY_ID: &str = "smtp";

/// Match a source IP to its owning VM among THIS host's allocations: the pinned, unforgeable
/// identity (the L2 source guard guarantees `peer_ip` is the slot's own IP). Pure (the store read
/// is the caller's), so the exact-match + host-filter discipline is unit-testable. An app VM's
/// allocation carries the BASE project id; a `.db` one carries `{base}.db`.
///
/// [R3] Filters by `host_id` exactly as `next_free_octet` does when ALLOCATING (an empty `host_id`
/// = single-node / pre-HA = ours), so the `peer_ip → project` map is 1:1 on each host even when HA
/// (a shared control store) legitimately reuses the same `172.16.0.x` on a different host's island.
/// Without this, an IP-collision across hosts could resolve a guest to a foreign project.
pub fn project_for_ip_in(
    allocs: &[VmAllocation],
    peer_ip: IpAddr,
    host_id: &str,
) -> Option<String> {
    let want = peer_ip.to_string();
    allocs
        .iter()
        .find(|a| a.ip == want && (a.host_id.is_empty() || a.host_id == host_id))
        .map(|a| a.project_id.clone())
}

/// A real project id: what an app VM's allocation carries. A rendered sibling id (`<p>.db`) has
/// a `.`, which no project id may contain, so it never passes.
fn is_app_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The `(tenant, project)` whose app VM holds `source_ip` on this host, if any.
fn gateway_owner_in(
    allocs: &impl ReadableTable<&'static str, &'static [u8]>,
    projects: &impl ReadableTable<&'static str, &'static [u8]>,
    source_ip: &str,
    host_id: &str,
) -> Result<Option<(String, String)>> {
    let Ok(ip) = source_ip.parse::<IpAddr>() else {
        return Ok(None);
    };
    // Every allocation on this host holding the address, not the first: a stale row beside the
    // live one (a crash between free and reuse) would otherwise pick whichever sorts first. Mail
    // spends a tenant's reputation and caps, so an address two rows claim names nobody.
    let want = ip.to_string();
    let mut owners = Vec::new();
    for entry in allocs.iter()? {
        let (_k, v) = entry?;
        let a = decode::<VmAllocation>(v.value())?;
        if a.ip == want && (a.host_id.is_empty() || a.host_id == host_id) {
            owners.push(a.project_id);
        }
    }
    let [project_id] = owners.as_slice() else {
        return Ok(None);
    };
    if !is_app_vm_id(project_id) {
        return Ok(None);
    }
    let Some(p) = projects.get(project_id.as_str())? else {
        return Ok(None);
    };
    let tenant = decode::<Project>(p.value())?.tenant_id;
    Ok(tenant.map(|t| (t, project_id.clone())))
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
    /// Who submits from `source_ip` on the gateway, if they can send **right now**: an app VM of
    /// a project on this host whose outbound is approved, provisioned and unpaused, and which
    /// isn't blocked for bandwidth (the terms [`Store::mail_key_sender`] gives a key). One read
    /// transaction. Only admission: `authorize_mail_send` resolves the address again.
    pub fn mail_gateway_sender(&self, source_ip: &str, host_id: &str) -> Result<Option<KeySender>> {
        let txn = self.db.begin_read()?;
        let owner = gateway_owner_in(
            &txn.open_table(VM_ALLOCATIONS)?,
            &txn.open_table(PROJECTS)?,
            source_ip,
            host_id,
        )?;
        let Some((tenant_id, project_id)) = owner else {
            return Ok(None);
        };
        if !Self::can_send_now_in(&txn, &tenant_id, &project_id)? {
            return Ok(None);
        }
        Ok(Some(KeySender {
            tenant_id,
            project_id,
        }))
    }

    /// The gate's step 1: the sender, from the key (API) or the source address (gateway, where a
    /// key is optional and must then be the same project's). `Err` is the refusal to answer.
    pub(super) fn send_principal_in(
        txn: &redb::WriteTransaction,
        req: &AuthorizeRequest,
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
        let Some(ip) = req.source_ip.as_deref() else {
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
            ip,
            host_id,
        )?;
        let Some((tenant_id, project_id)) = owner else {
            return Ok(Err(unauthorized(
                "mail submission is open only to a project's app VM",
            )));
        };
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
