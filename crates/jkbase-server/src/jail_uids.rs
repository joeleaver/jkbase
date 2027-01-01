//! Whom the jailed VMs' processes run as. Nobody else on the host may have one of these uids: what
//! [`crate::vmm_fence`] says of a VM's process, it says of them.

use std::ops::RangeInclusive;

/// Every build VM. Above the uids of users (`UID_MAX`, 60000) and below the subordinate ones
/// (`SUB_UID_MIN`, 100000), where Ubuntu gives the first user 100000-165535 for containers.
pub(crate) const BUILD: u32 = 90_000;
/// A mail VM: this plus the last octet of its address, so no two live ones share a uid.
pub(crate) const MAIL_BASE: u32 = 200_000;
/// An app's or a database's VM, likewise: their slots are of one kind, and never
/// the same one.
pub(crate) const TENANT_BASE: u32 = 210_000;
/// The last octets there are slots for.
const SLOTS: RangeInclusive<u32> = 2..=254;

/// All of them, and no others.
pub(crate) fn all() -> [RangeInclusive<u32>; 3] {
    let slots = |base| base + SLOTS.start()..=base + SLOTS.end();
    [BUILD..=BUILD, slots(MAIL_BASE), slots(TENANT_BASE)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm_identity::VmRole;
    use crate::vm_launch::jail_uid;

    #[test]
    fn each_slots_uids_are_among_them_and_the_next_ones_are_not() {
        let of = |role| (0..1000).filter_map(move |n| jail_uid(role, &format!("tap{n}")).ok());
        for (role, uids) in [(VmRole::Mail, 1), (VmRole::App, 2), (VmRole::Db, 2)] {
            assert!(of(role).eq(all()[uids].clone()), "the slots are others now");
        }
        let is_one = |uid| all().iter().any(|r| r.contains(&uid));
        for base in [MAIL_BASE, TENANT_BASE] {
            assert!(is_one(base + 2) && is_one(base + 254));
            assert!(!is_one(base + 1) && !is_one(base + 255));
        }
        assert!(is_one(BUILD) && !is_one(BUILD + 1) && !is_one(0));
    }
}
