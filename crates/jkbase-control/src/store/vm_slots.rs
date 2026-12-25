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
//! * **A slot rests between two VMs.** What the host still had open to the last one would go on to
//!   the next. So a removed allocation's slot is retired ([`Store::remove_vm_allocation`]), and
//!   counts as taken until the host has dropped all that and says so ([`Store::release_slot`]).
//! * **A VM's own resting slot is its own again.** Whatever is left on it is the same customer's, so
//!   a VM allocated anew takes it back rather than a second one. Otherwise a project whose first boot
//!   keeps failing, or that is dropped and deployed over and over, would have a slot resting for each
//!   time. Only while the host is at work on the slot ([`Store::claim_retired`]), one at a time, does
//!   the VM get another: a VM has at most two, the resting ones included.
//!
//! [R3] Every check is per host island: an allocation with an empty `host_id` (single-node / pre-HA)
//! is on every host's island, any other only on its own. Each host runs the same `/24` on its own
//! bridge, so two hosts reuse `172.16.0.x` legitimately.

use super::*;
use crate::host_clock::HeldSince;
use jkbase_common::vm_role::base_project_id;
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

/// Whose VM a slot was: the customer, and the project's incarnation.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SlotOwner {
    tenant: Option<String>,
    generation: Option<String>,
}

impl SlotOwner {
    /// The same project still, or the same customer's of that name. Not another's who took the name.
    fn is(&self, other: &Self) -> bool {
        (self.generation.is_some() && self.generation == other.generation)
            || (self.tenant.is_some() && self.tenant == other.tenant)
    }

    /// The owner of `vm_id`'s registered project.
    fn registered(txn: &redb::WriteTransaction, vm_id: &str) -> Result<Option<Self>> {
        let table = txn.open_table(PROJECTS)?;
        let Some(row) = table.get(base_project_id(vm_id))? else {
            return Ok(None);
        };
        let p: Project = serde_json::from_slice(row.value())?;
        Ok(Some(SlotOwner {
            tenant: p.tenant_id,
            generation: p.generation,
        }))
    }

    /// The same, or if the project is being deleted, who had it.
    fn last(txn: &redb::WriteTransaction, vm_id: &str) -> Result<Option<Self>> {
        if let Some(owner) = Self::registered(txn, vm_id)? {
            return Ok(Some(owner));
        }
        let table = txn.open_table(PROJECT_TOMBSTONES)?;
        let Some(row) = table.get(base_project_id(vm_id))? else {
            return Ok(None);
        };
        let t: ProjectTombstone = serde_json::from_slice(row.value())?;
        Ok(Some(SlotOwner {
            tenant: t.tenant_id,
            generation: t.generation,
        }))
    }
}

/// A slot between two VMs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetiredSlot {
    /// This retirement's own: the same slot retired again has another.
    pub id: String,
    /// The allocation that last held it.
    pub alloc: VmAllocation,
    /// `None` = not known: only the host's release frees it.
    owner: Option<SlotOwner>,
}

/// The retired slot the host is at work on, by its [`RetiredSlot::id`]. In memory: a server that
/// ends has stopped working on it.
pub(super) type Claimed = Arc<std::sync::Mutex<Option<String>>>;

fn claimed(c: &Claimed) -> std::sync::MutexGuard<'_, Option<String>> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

/// While this lives the slot stays retired: nobody gets it, its last VM included.
pub struct ClaimedSlot {
    slot: RetiredSlot,
    claimed: Claimed,
}

impl Drop for ClaimedSlot {
    fn drop(&mut self) {
        *claimed(&self.claimed) = None;
    }
}

/// No slot is free on a host. Some may rest, and are free within minutes.
#[derive(Debug)]
pub struct NoFreeSlot {
    host_id: String,
}

impl std::fmt::Display for NoFreeSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let host = &self.host_id;
        write!(
            f,
            "no available IP addresses in host {host:?}'s 172.16.0.0/24 island"
        )
    }
}

impl std::error::Error for NoFreeSlot {}

/// Whether a row of `held` on `host_id`'s island has the address of `a`.
fn has_address(held: &[VmAllocation], host_id: &str, a: &VmAllocation) -> bool {
    held.iter().any(|h| on_island(h, host_id) && h.ip == a.ip)
}

fn retired_key(a: &VmAllocation) -> String {
    format!("{}|{}", a.host_id, a.ip)
}

/// Retire the slot `alloc` held.
pub(super) fn retire_in(txn: &redb::WriteTransaction, alloc: &VmAllocation) -> Result<()> {
    let row = serde_json::to_vec(&RetiredSlot {
        id: projects::mint_generation(),
        alloc: alloc.clone(),
        owner: SlotOwner::last(txn, &alloc.project_id)?,
    })?;
    let mut table = txn.open_table(RETIRED_SLOTS)?;
    table.insert(retired_key(alloc).as_str(), row.as_slice())?;
    Ok(())
}

/// Take back the slot that `vm_id` itself last held on `host_id`, if it rests and is still its
/// customer's. Not one that a row of `held` has as well.
fn take_back(
    txn: &redb::WriteTransaction,
    held: &[VmAllocation],
    vm_id: &str,
    host_id: &str,
    claimed: Option<&str>,
) -> Result<Option<(String, String, String)>> {
    let Some(owner) = SlotOwner::registered(txn, vm_id)? else {
        return Ok(None);
    };
    let mut table = txn.open_table(RETIRED_SLOTS)?;
    let mut own = None;
    for entry in table.iter()? {
        let slot: RetiredSlot = serde_json::from_slice(entry?.1.value())?;
        let a = &slot.alloc;
        if a.project_id == vm_id
            && a.host_id == host_id
            && slot.owner.as_ref().is_some_and(|o| o.is(&owner))
            && claimed != Some(slot.id.as_str())
            && !held
                .iter()
                .any(|h| on_island(h, host_id) && (h.ip == a.ip || h.tap_device == a.tap_device))
        {
            own = Some(slot.alloc);
            break;
        }
    }
    let Some(a) = own else { return Ok(None) };
    table.remove(retired_key(&a).as_str())?;
    Ok(Some((a.tap_device, a.ip, a.mac)))
}

/// The allocations of the retired slots.
fn retired_rows(txn: &redb::WriteTransaction) -> Result<Vec<VmAllocation>> {
    let mut rows = Vec::new();
    for entry in txn.open_table(RETIRED_SLOTS)?.iter()? {
        rows.push(serde_json::from_slice::<RetiredSlot>(entry?.1.value())?.alloc);
    }
    Ok(rows)
}

/// The allocations except `skip`'s.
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
    let host_id = host_id.to_string();
    NoFreeSlot { host_id }.into()
}

impl Store {
    /// The VM allocation for `vm_id` (a project id, or a sibling such as `{id}.db`), creating it on
    /// `host_id` if it has none. Returns it and whether it was created here. An existing row is
    /// returned verbatim (a redeploy keeps its address). `host_id` is the caller's own host: the
    /// stamp ([`VmAllocation::held_since`]) is read off its clock. Choosing the slot and writing the row share
    /// one write transaction, so no concurrent allocation can take the same address. [`NoFreeSlot`]
    /// if the island is full.
    pub fn allocate_vm(
        &self,
        vm_id: &str,
        host_id: &str,
        slot: SlotIdentity,
    ) -> Result<(VmAllocation, bool)> {
        let mut allocs = self.allocate_vms(&[vm_id], host_id, slot)?;
        Ok(allocs.remove(0))
    }

    /// [`Store::allocate_vm`] of several VMs that are of no use without each other: all, in the
    /// order of `vm_ids`, or on an error none.
    pub fn allocate_vms(
        &self,
        vm_ids: &[&str],
        host_id: &str,
        slot: SlotIdentity,
    ) -> Result<Vec<(VmAllocation, bool)>> {
        let txn = self.db.begin_write()?;
        let mut allocs = Vec::new();
        {
            let mut table = txn.open_table(VM_ALLOCATIONS)?;
            for &vm_id in vm_ids {
                if let Some(v) = table.get(vm_id)? {
                    allocs.push((serde_json::from_slice(v.value())?, false));
                    continue;
                }
                let mut others = rows_except(&table, vm_id)?;
                let at_work = claimed(&self.claimed_slot).clone();
                let own = take_back(&txn, &others, vm_id, host_id, at_work.as_deref())?;
                let (tap_device, ip, mac) = match own {
                    Some(own) => own,
                    None => {
                        others.extend(retired_rows(&txn)?);
                        free_slot(&others, host_id, slot).ok_or_else(|| island_full(host_id))?
                    }
                };
                let alloc = VmAllocation {
                    project_id: vm_id.to_string(),
                    ip,
                    tap_device,
                    mac,
                    // HA P3: the host that first deploys a VM owns it (initial placement); the
                    // leader reassigns on host death. On a single node this is the one live host.
                    host_id: host_id.to_string(),
                    placement_epoch: 1,
                    held_since: Some(HeldSince::now(host_id)),
                };
                table.insert(vm_id, serde_json::to_vec(&alloc)?.as_slice())?;
                allocs.push((alloc, true));
            }
        }
        // Nothing new: there is nothing to write (dropped, a transaction is undone).
        if allocs.iter().any(|(_, created)| *created) {
            txn.commit()?;
        }
        Ok(allocs)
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
            // A row of no host is on every island, the new one too: its slot stays its own.
            if !alloc.host_id.is_empty() && alloc.host_id != new_host {
                retire_in(&txn, &alloc)?;
            }
            let mut others = rows_except(&table, vm_id)?;
            others.extend(retired_rows(&txn)?);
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

    /// The retired slots on `host_id`'s island. Not one that an allocation still has, as with
    /// [`Store::allocate_vm`]'s duplicates: that is a VM's.
    pub fn retired_slots(&self, host_id: &str) -> Result<Vec<RetiredSlot>> {
        let held = self.list_vm_allocations()?;
        let table = self.db.begin_read()?.open_table(RETIRED_SLOTS)?;
        let mut rows: Vec<RetiredSlot> = Vec::new();
        for entry in table.iter()? {
            rows.push(serde_json::from_slice(entry?.1.value())?);
        }
        rows.retain(|r| on_island(&r.alloc, host_id) && !has_address(&held, host_id, &r.alloc));
        Ok(rows)
    }

    /// Keep `slot` from its last VM, for the host to work on it: that VM would boot under the work.
    /// `None` if it has the slot again, or somebody works on one already.
    pub fn claim_retired(&self, slot: &RetiredSlot, host_id: &str) -> Result<Option<ClaimedSlot>> {
        // redb has one writer: no allocation is between its look at the claim and its commit.
        let txn = self.db.begin_write()?;
        let table = txn.open_table(RETIRED_SLOTS)?;
        let there = match table.get(retired_key(&slot.alloc).as_str())? {
            Some(row) => serde_json::from_slice::<RetiredSlot>(row.value())?.id == slot.id,
            None => false,
        };
        let held = rows_except(&txn.open_table(VM_ALLOCATIONS)?, "")?;
        let mut at_work = claimed(&self.claimed_slot);
        if !there || at_work.is_some() || has_address(&held, host_id, &slot.alloc) {
            return Ok(None);
        }
        *at_work = Some(slot.id.clone());
        Ok(Some(ClaimedSlot {
            slot: slot.clone(),
            claimed: self.claimed_slot.clone(),
        }))
    }

    /// The host has nothing left that is tied to the slot: the next VM may have it.
    pub fn release_slot(&self, claimed: ClaimedSlot) -> Result<()> {
        let txn = self.db.begin_write()?;
        txn.open_table(RETIRED_SLOTS)?
            .remove(retired_key(&claimed.slot.alloc).as_str())?;
        txn.commit()?;
        Ok(())
    }
}
