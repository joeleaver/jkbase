//! VM address slots: which `172.16.0.x` (and TAP) a VM holds on its host's island, and which VM a
//! source address names. Both halves of one invariant live here: **on a host, an address names at
//! most one allocation**.
//!
//! Several host services take a guest's source address as its identity (the per-TAP L2 source
//! guard pins it to the slot, so it can't be forged): the managed-DB gateway hands the owner's
//! splice secret to it, the DNS forwarder attributes queries by it, mail submission spends the
//! owner's reputation with it. If two rows claimed one address, the first match would hand one
//! tenant's VM another project's identity. So:
//!
//! * **Allocation is atomic.** [`Store::allocate_vm`] and [`Store::reassign_vm`] choose the slot and
//!   write the row in ONE redb write transaction (redb serialises writers), so two concurrent
//!   deploys, an app deploy racing a `.db` allocation, or an HA move onto a host whose slot is taken
//!   can't produce two rows with one address. (Listing, then saving in a second transaction, could.)
//! * **Lookup refuses a shared address.** [`project_for_ip_in`] names an owner only when exactly one
//!   allocation on this host claims the address, so a duplicate that slips in anyway (old data, a
//!   stale row beside a live one) names nobody instead of whichever row sorts first.
//!
//! [R3] Every check is per host island: an allocation with an empty `host_id` (single-node / pre-HA)
//! is on every host's island, any other only on its own. Each host runs the same `/24` on its own
//! bridge, so two hosts reuse `172.16.0.x` legitimately.

use super::*;
use crate::host_clock::HeldSince;
use std::net::IpAddr;

/// A slot's `(tap, ip, mac)` for a last octet. The caller's (the host owns TAP naming); it must be
/// injective in each component so distinct octets never share an address or a TAP.
pub type SlotIdentity<'a> = &'a dyn Fn(u8) -> (String, String, String);

/// Whether `a` sits on `host_id`'s island (an empty `host_id` = single-node / pre-HA = ours).
fn on_island(a: &VmAllocation, host_id: &str) -> bool {
    a.host_id.is_empty() || a.host_id == host_id
}

/// The project whose VM holds `peer_ip` on this host: the sole allocation on `host_id`'s island
/// claiming it, or `None` if none or several do. An app VM's allocation carries the BASE project id;
/// a `.db` one carries `{base}.db`. Pure (the store read is the caller's), and the ONE definition
/// every source-address identity uses (DB gateway, DNS forwarder, mail submission).
pub fn project_for_ip_in(
    allocs: &[VmAllocation],
    peer_ip: IpAddr,
    host_id: &str,
) -> Option<String> {
    alloc_for_ip_in(allocs, peer_ip, host_id).map(|a| a.project_id.clone())
}

/// The allocation [`project_for_ip_in`] names, whole: for a caller that also needs when it took
/// the address (`held_since`).
pub fn alloc_for_ip_in<'a>(
    allocs: &'a [VmAllocation],
    peer_ip: IpAddr,
    host_id: &str,
) -> Option<&'a VmAllocation> {
    let want = peer_ip.to_string();
    let mut claims = allocs
        .iter()
        .filter(|a| a.ip == want && on_island(a, host_id));
    let owner = claims.next()?;
    // A second claimant (a stale row beside the live one, or a duplicate from before allocation was
    // atomic) means the address can't say who is speaking: name nobody.
    claims.next().is_none().then_some(owner)
}

/// A free slot on `host_id`'s island among `others` (rows other than the one being placed): the
/// lowest octet whose address and TAP no island row holds.
fn free_slot(
    others: &[VmAllocation],
    host_id: &str,
    slot: SlotIdentity,
) -> Option<(String, String, String)> {
    let island: Vec<&VmAllocation> = others.iter().filter(|a| on_island(a, host_id)).collect();
    (2..=254u8).find_map(|o| {
        let (tap, ip, mac) = slot(o);
        let taken = island.iter().any(|a| a.ip == ip || a.tap_device == tap);
        (!taken).then_some((tap, ip, mac))
    })
}

/// Every allocation row except `skip`'s.
fn rows_except(
    table: &impl ReadableTable<&'static str, &'static [u8]>,
    skip: &str,
) -> Result<Vec<VmAllocation>> {
    let mut rows = Vec::new();
    for entry in table.iter()? {
        let (k, v) = entry?;
        if k.value() != skip {
            rows.push(serde_json::from_slice(v.value())?);
        }
    }
    Ok(rows)
}

fn island_full(host_id: &str) -> anyhow::Error {
    anyhow::anyhow!("no available IP addresses in host {host_id:?}'s 172.16.0.0/24 island")
}

impl Store {
    /// The VM allocation for `vm_id` (a project id, or a sibling such as `{id}.db`), creating it on
    /// `host_id` if it has none. Returns it and whether it was created here. An existing row is
    /// returned verbatim (a redeploy keeps its address). `host_id` is the caller's own host: the
    /// stamp ([`VmAllocation::held_since`]) is read off its clock. Choosing the slot and writing the row share
    /// one write transaction, so no concurrent allocation can take the same address.
    pub fn allocate_vm(
        &self,
        vm_id: &str,
        host_id: &str,
        slot: SlotIdentity,
    ) -> Result<(VmAllocation, bool)> {
        let txn = self.db.begin_write()?;
        let alloc = {
            let mut table = txn.open_table(VM_ALLOCATIONS)?;
            if let Some(v) = table.get(vm_id)? {
                return Ok((serde_json::from_slice(v.value())?, false));
            }
            let others = rows_except(&table, vm_id)?;
            let (tap_device, ip, mac) =
                free_slot(&others, host_id, slot).ok_or_else(|| island_full(host_id))?;
            let alloc = VmAllocation {
                project_id: vm_id.to_string(),
                ip,
                tap_device,
                mac,
                // HA P3: the host that first deploys a VM owns it (initial placement); the leader
                // reassigns on host death. On a single node this is the one live host.
                host_id: host_id.to_string(),
                placement_epoch: 1,
                held_since: Some(HeldSince::now(host_id)),
            };
            table.insert(vm_id, serde_json::to_vec(&alloc)?.as_slice())?;
            alloc
        };
        txn.commit()?;
        Ok((alloc, true))
    }

    /// HA: move `vm_id`'s allocation to `new_host` and bump its placement epoch. It keeps its slot
    /// unless another allocation on `new_host`'s island holds that address or TAP; then it takes a
    /// free slot there (it boots fresh on the new host, which reads the address from this row).
    /// `Ok(None)` if `vm_id` has no allocation; an error, writing nothing, if the island is full.
    /// One write transaction, like [`Store::allocate_vm`]. `here` is the caller's own host (the
    /// leader's, often not `new_host`): the stamp is its clock's, which `new_host` can't place, so
    /// mail attestation there refuses the address until it is allocated anew (`host_clock`).
    pub fn reassign_vm(
        &self,
        vm_id: &str,
        new_host: &str,
        here: &str,
        slot: SlotIdentity,
    ) -> Result<Option<VmAllocation>> {
        let txn = self.db.begin_write()?;
        let alloc = {
            let mut table = txn.open_table(VM_ALLOCATIONS)?;
            let mut alloc: VmAllocation = match table.get(vm_id)? {
                Some(v) => serde_json::from_slice(v.value())?,
                None => return Ok(None),
            };
            let others = rows_except(&table, vm_id)?;
            alloc.host_id = new_host.to_string();
            alloc.placement_epoch = alloc.placement_epoch.saturating_add(1);
            // On `new_host`'s island the address is new to this row (another VM may have held it
            // there), whether or not the slot changes.
            alloc.held_since = Some(HeldSince::now(here));
            let clash = others
                .iter()
                .filter(|a| on_island(a, new_host))
                .any(|a| a.ip == alloc.ip || a.tap_device == alloc.tap_device);
            if clash {
                let (tap, ip, mac) =
                    free_slot(&others, new_host, slot).ok_or_else(|| island_full(new_host))?;
                (alloc.tap_device, alloc.ip, alloc.mac) = (tap, ip, mac);
            }
            table.insert(vm_id, serde_json::to_vec(&alloc)?.as_slice())?;
            alloc
        };
        txn.commit()?;
        Ok(Some(alloc))
    }
}
