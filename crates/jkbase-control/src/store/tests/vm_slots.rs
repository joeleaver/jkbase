//! VM address slots: allocation never gives two live allocations one address on a host, and a
//! source address that several allocations claim names nobody.

use super::*;
use std::net::IpAddr;
use std::sync::{Arc, Barrier};

/// The host's slot map (`jkbase-server`'s `tap::slot_identity`).
fn slot(octet: u8) -> (String, String, String) {
    (
        format!("tap{}", octet - 2),
        format!("172.16.0.{octet}"),
        format!("AA:FC:00:00:00:{octet:02X}"),
    )
}

/// A row written as-is (old data, a peer host's VM), bypassing allocation.
fn row(store: &Store, vm_id: &str, octet: u8, host_id: &str) {
    let (tap_device, ip, mac) = slot(octet);
    store
        .save_vm_allocation(&VmAllocation {
            project_id: vm_id.into(),
            ip,
            tap_device,
            mac,
            host_id: host_id.into(),
            placement_epoch: 1,
            held_since: None,
        })
        .unwrap();
}

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn concurrent_allocations_never_share_an_address() {
    // Many deploys at once, app and `.db` VMs alike, all released by one barrier so their
    // allocations overlap. Listing then saving in separate transactions handed several of them the
    // same octet; choosing and writing in one transaction can't.
    let (store, path) = tmp_db();
    const N: usize = 48;
    let barrier = Arc::new(Barrier::new(N));
    let handles: Vec<_> = (0..N)
        .map(|i| {
            let (store, barrier) = (store.clone(), barrier.clone());
            std::thread::spawn(move || {
                let id = if i % 2 == 0 {
                    format!("p{i}")
                } else {
                    format!("p{}.db", i - 1)
                };
                barrier.wait();
                store.allocate_vm(&id, "h", &slot).unwrap()
            })
        })
        .collect();
    let allocs: Vec<VmAllocation> = handles
        .into_iter()
        .map(|h| {
            let (a, created) = h.join().unwrap();
            assert!(created);
            a
        })
        .collect();
    let ips: std::collections::HashSet<_> = allocs.iter().map(|a| a.ip.as_str()).collect();
    let taps: std::collections::HashSet<_> = allocs.iter().map(|a| a.tap_device.as_str()).collect();
    assert_eq!(ips.len(), N, "two VMs were given one address");
    assert_eq!(taps.len(), N, "two VMs were given one TAP");
    assert_eq!(store.list_vm_allocations().unwrap().len(), N);
    let _ = std::fs::remove_file(path);
}

#[test]
fn allocation_reuses_a_row_and_is_scoped_per_host_island() {
    let (store, path) = tmp_db();
    row(&store, "p1", 2, "me");
    row(&store, "p2", 3, "me");
    row(&store, "peer1", 2, "peer"); // a peer reuses .2 on ITS island: ignored for us
    row(&store, "peer2", 4, "peer");
    row(&store, "legacy", 5, ""); // empty host_id = every island's

    // me: own {2,3} + legacy {5}; the peer's {2,4} don't count → .4.
    let before = crate::host_clock::mono_ms();
    let (a, created) = store.allocate_vm("new", "me", &slot).unwrap();
    assert!(created);
    // Stamped with when it took the address, on this host's monotonic clock (mail attestation
    // tells holdings apart by it).
    let held = a.held_since.clone().unwrap();
    assert_eq!(
        (held.host_id.as_str(), held.boot_id.as_str()),
        ("me", crate::host_clock::boot_id())
    );
    assert!(held.mono_ms >= before && held.mono_ms <= crate::host_clock::mono_ms());
    assert_eq!(
        (a.ip.as_str(), a.tap_device.as_str()),
        ("172.16.0.4", "tap2")
    );
    assert_eq!((a.host_id.as_str(), a.placement_epoch), ("me", 1));
    // peer: own {2,4} + legacy {5} → .3.
    let (b, _) = store.allocate_vm("newpeer", "peer", &slot).unwrap();
    assert_eq!(b.ip, "172.16.0.3");

    // A redeploy keeps its row verbatim, whichever host asks.
    let (again, created) = store.allocate_vm("p1", "peer", &slot).unwrap();
    assert!(!created);
    assert_eq!(
        (again.ip.as_str(), again.host_id.as_str(), again.held_since),
        ("172.16.0.2", "me", None)
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_full_island_refuses_and_writes_nothing() {
    let (store, path) = tmp_db();
    for o in 2..=254u8 {
        row(&store, &format!("p{o}"), o, "h");
    }
    assert!(store.allocate_vm("late", "h", &slot).is_err());
    assert!(store.get_vm_allocation("late").unwrap().is_none());
    // Another host's island is untouched by ours.
    assert_eq!(
        store.allocate_vm("late", "other", &slot).unwrap().0.ip,
        "172.16.0.2"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn reassignment_keeps_a_free_slot_and_moves_off_a_taken_one() {
    let (store, path) = tmp_db();
    row(&store, "keep", 7, "dead");
    row(&store, "clash", 2, "dead");
    row(&store, "live", 2, "alive"); // holds .2 on the destination island

    // .7 is free on `alive`: same slot, new owner, epoch bumped.
    let k = store
        .reassign_vm("keep", "alive", "leader", &slot)
        .unwrap()
        .unwrap();
    assert_eq!((k.ip.as_str(), k.host_id.as_str()), ("172.16.0.7", "alive"));
    assert_eq!(k.placement_epoch, 2);
    // A new holding of the address on `alive`'s island, slot kept or not: stamped anew, on the
    // clock of the host that wrote it (the leader's).
    assert_eq!(k.held_since.as_ref().unwrap().host_id, "leader");

    // .2 is `live`'s on `alive`: the moved VM takes the lowest free slot there instead.
    let c = store
        .reassign_vm("clash", "alive", "leader", &slot)
        .unwrap()
        .unwrap();
    assert_eq!(
        (c.ip.as_str(), c.tap_device.as_str(), c.mac.as_str()),
        ("172.16.0.3", "tap1", "AA:FC:00:00:00:03")
    );
    assert_eq!(store.get_vm_allocation("clash").unwrap().unwrap().ip, c.ip);
    assert_eq!(
        project_for_ip_in(
            &store.list_vm_allocations().unwrap(),
            ip("172.16.0.2"),
            "alive"
        )
        .as_deref(),
        Some("live"),
        "the move must not make .2 ambiguous on the new host"
    );

    assert!(
        store
            .reassign_vm("nobody", "alive", "leader", &slot)
            .unwrap()
            .is_none()
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn reassignment_onto_a_full_island_writes_nothing() {
    let (store, path) = tmp_db();
    for o in 2..=254u8 {
        row(&store, &format!("p{o}"), o, "full");
    }
    row(&store, "orphan", 9, "dead");
    assert!(
        store
            .reassign_vm("orphan", "full", "leader", &slot)
            .is_err()
    );
    let a = store.get_vm_allocation("orphan").unwrap().unwrap();
    assert_eq!((a.host_id.as_str(), a.placement_epoch), ("dead", 1));
    let _ = std::fs::remove_file(path);
}

#[test]
fn an_address_two_allocations_claim_names_nobody() {
    let (store, path) = tmp_db();
    row(&store, "a", 2, "h");
    row(&store, "b", 3, "h");
    row(&store, "far", 3, "other"); // another host's island: not a second claim here
    let allocs = store.list_vm_allocations().unwrap();
    assert_eq!(
        project_for_ip_in(&allocs, ip("172.16.0.2"), "h").as_deref(),
        Some("a")
    );
    assert_eq!(
        project_for_ip_in(&allocs, ip("172.16.0.3"), "h").as_deref(),
        Some("b")
    );

    // A stale row (a torn-down VM's, left beside the live one) or a duplicate from before
    // allocation was atomic: the address names neither, never whichever row sorts first.
    row(&store, "stale", 2, "h");
    row(&store, "legacy", 3, "");
    let allocs = store.list_vm_allocations().unwrap();
    assert_eq!(project_for_ip_in(&allocs, ip("172.16.0.2"), "h"), None);
    assert_eq!(project_for_ip_in(&allocs, ip("172.16.0.3"), "h"), None);
    // On `other` the legacy row (every island's) now shares .3 with `far` too.
    assert_eq!(project_for_ip_in(&allocs, ip("172.16.0.3"), "other"), None);
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_removed_allocations_slot_is_nobodys_until_released() {
    let (store, path) = tmp_db();
    let (old, _) = store.allocate_vm("old", "h", &slot).unwrap();
    assert!(store.remove_vm_allocation("old").unwrap());
    assert!(!store.remove_vm_allocation("old").unwrap());

    // Not even that of the next project of the name, when nobody knows whose the last was.
    for id in ["next", "old"] {
        assert_ne!(store.allocate_vm(id, "h", &slot).unwrap().0.ip, old.ip);
    }
    // Another host has its own.
    let far = store.allocate_vm("far", "other", &slot).unwrap().0;
    assert_eq!(far.ip, old.ip);
    assert!(store.retired_slots("other").unwrap().is_empty());

    // It outlives the server.
    drop(store);
    let store = Store::open(&path).unwrap();
    let retired = store.retired_slots("h").unwrap();
    assert_eq!(retired.len(), 1);
    assert_eq!(
        (&retired[0].alloc.ip, &retired[0].alloc.tap_device),
        (&old.ip, &old.tap_device)
    );
    let claimed = store.claim_retired(&retired[0], "h").unwrap();
    store.release_slot(claimed.unwrap()).unwrap();
    assert!(store.retired_slots("h").unwrap().is_empty());
    assert_eq!(store.allocate_vm("late", "h", &slot).unwrap().0.ip, old.ip);
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_move_retires_the_slot_it_leaves_and_takes_no_retired_one() {
    let (store, path) = tmp_db();
    row(&store, "gone", 7, "alive");
    store.remove_vm_allocation("gone").unwrap();
    row(&store, "moved", 7, "dead");
    row(&store, "legacy", 9, "");

    let moved = store.reassign_vm("moved", "alive", "leader", &slot);
    assert_eq!(moved.unwrap().unwrap().ip, "172.16.0.2");
    let left = store.retired_slots("dead").unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].alloc.ip, "172.16.0.7");
    // A row of no host was on the new island already.
    let kept = store.reassign_vm("legacy", "alive", "leader", &slot);
    assert_eq!(kept.unwrap().unwrap().ip, "172.16.0.9");
    assert_eq!(store.retired_slots("alive").unwrap().len(), 1);
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_duplicates_slot_is_not_offered_for_release_while_the_other_has_it() {
    let (store, path) = tmp_db();
    row(&store, "stale", 5, "h");
    row(&store, "live", 5, "h");
    store.remove_vm_allocation("stale").unwrap();
    assert!(store.retired_slots("h").unwrap().is_empty());
    store.remove_vm_allocation("live").unwrap();
    assert_eq!(store.retired_slots("h").unwrap().len(), 1);
    let _ = std::fs::remove_file(path);
}

fn project(store: &Store, id: &str, tenant: &str) {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Active,
            vm_ip: None,
            domains: vec![],
            generation: None,
            offsite_backup: false,
        })
        .unwrap();
}

/// A first boot that keeps failing, or a database dropped over and over: one slot each, not one for
/// every time.
#[test]
fn a_vm_takes_its_own_resting_slot_back() {
    let (store, path) = tmp_db();
    project(&store, "p", "t1");
    let mut stamps = std::collections::HashSet::new();
    for _ in 0..20 {
        for (vm, ip) in [("p", "172.16.0.2"), ("p.db", "172.16.0.3")] {
            let (a, created) = store.allocate_vm(vm, "h", &slot).unwrap();
            assert!(created && a.ip == ip, "{vm}: {}", a.ip);
            assert!(a.held_since.is_some());
        }
        assert!(store.retired_slots("h").unwrap().is_empty());
        for vm in ["p", "p.db"] {
            store.remove_vm_allocation(vm).unwrap();
        }
        let retired = store.retired_slots("h").unwrap();
        assert_eq!(retired.len(), 2);
        stamps.extend(retired.into_iter().map(|r| r.id));
    }
    assert_eq!(stamps.len(), 40, "every rest is one of its own");
    // Nobody else's, not of the same customer either.
    project(&store, "q", "t1");
    let q = store.allocate_vm("q", "h", &slot).unwrap().0;
    assert_eq!(q.ip, "172.16.0.4");
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_deleted_projects_slot_goes_back_to_its_customer_only() {
    for (next, same) in [("t1", true), ("t2", false)] {
        let (store, path) = tmp_db();
        project(&store, "p", "t1");
        let old = store.allocate_vm("p", "h", &slot).unwrap().0;
        store.tombstone_project("p").unwrap();
        store.remove_vm_allocation("p").unwrap();
        store.clear_project_tombstone("p").unwrap();
        project(&store, "p", next);
        let new = store.allocate_vm("p", "h", &slot).unwrap().0;
        assert_eq!(new.ip == old.ip, same, "{next}");
        let _ = std::fs::remove_file(path);
    }
}

/// The host's work on a slot (it deletes the TAP, for one) and its VM's return exclude each other.
#[test]
fn a_claimed_slot_isnt_taken_back_nor_a_taken_one_claimed() {
    let (store, path) = tmp_db();
    project(&store, "p", "t1");
    let first = store.allocate_vm("p", "h", &slot).unwrap().0;
    store.remove_vm_allocation("p").unwrap();
    let rest = store.retired_slots("h").unwrap().remove(0);

    let claimed = store.claim_retired(&rest, "h").unwrap().unwrap();
    assert!(store.claim_retired(&rest, "h").unwrap().is_none());
    let second = store.allocate_vm("p", "h", &slot).unwrap().0;
    assert_ne!(second.ip, first.ip);
    store.remove_vm_allocation("p").unwrap();
    // One at a time is claimed, so it goes no further than two.
    assert_eq!(store.allocate_vm("p", "h", &slot).unwrap().0.ip, second.ip);
    store.remove_vm_allocation("p").unwrap();
    drop(claimed);

    assert_eq!(store.allocate_vm("p", "h", &slot).unwrap().0.ip, first.ip);
    assert!(store.claim_retired(&rest, "h").unwrap().is_none(), "in use");
    store.remove_vm_allocation("p").unwrap();
    assert!(
        store.claim_retired(&rest, "h").unwrap().is_none(),
        "retired anew: it rests from now"
    );
    assert_eq!(store.retired_slots("h").unwrap().len(), 2);
    let _ = std::fs::remove_file(path);
}

#[test]
fn several_vms_get_their_slots_together_or_none() {
    let (store, path) = tmp_db();
    for octet in 3..=254 {
        row(&store, &format!("v{octet}"), octet, "h");
    }
    let e = store.allocate_vms(&["p", "p.db"], "h", &slot).unwrap_err();
    assert!(e.is::<NoFreeSlot>(), "{e:#}");
    assert!(store.get_vm_allocation("p").unwrap().is_none());
    assert!(store.retired_slots("h").unwrap().is_empty());
    // The one that was free still is.
    assert_eq!(
        store.allocate_vm("q", "h", &slot).unwrap().0.ip,
        "172.16.0.2"
    );
    // Whoever has one needs none.
    let kept = store.allocate_vms(&["q", "v9"], "h", &slot).unwrap();
    assert!(kept.iter().all(|(_, created)| !created));
    let _ = std::fs::remove_file(path);
}
