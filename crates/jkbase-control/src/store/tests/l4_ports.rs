use super::*;

#[test]
fn l4_port_allocations_crud_sticky_and_quarantine() {
    let (store, _p) = tmp_db();

    let a = |name: &str, ext: u16, pinned: bool| PortAllocation {
        project_id: "proj".into(),
        name: name.into(),
        proto: "udp".into(),
        external_port: ext,
        guest_port: 9987,
        agent_udp_port: 40000 + ext,
        pinned,
        host_id: String::new(),
        placement_epoch: 0,
    };

    // Upsert + get by composite key; host-asserted sticky fields round-trip.
    store.save_port_allocation(&a("voice", 20001, true)).unwrap();
    store.save_port_allocation(&a("alt", 20002, false)).unwrap();
    let got = store.get_port_allocation("proj", "voice").unwrap().unwrap();
    assert_eq!(got.external_port, 20001);
    assert_eq!(got.agent_udp_port, 60001);
    assert!(got.pinned);

    // A same-prefix sibling project must NOT bleed into the per-project range scan.
    store
        .save_port_allocation(&PortAllocation {
            project_id: "proj2".into(),
            name: "voice".into(),
            proto: "udp".into(),
            external_port: 20003,
            guest_port: 9987,
            agent_udp_port: 60003,
            pinned: false,
            host_id: String::new(),
            placement_epoch: 0,
        })
        .unwrap();
    let mine = store.list_port_allocations_for_project("proj").unwrap();
    assert_eq!(mine.len(), 2);
    assert!(mine.iter().all(|p| p.project_id == "proj"));
    assert_eq!(store.list_port_allocations().unwrap().len(), 3);

    // Remove-one then remove-all clears only this project; the sibling survives.
    assert!(store.remove_port_allocation("proj", "alt").unwrap());
    assert_eq!(store.remove_all_port_allocations("proj").unwrap(), 1);
    assert!(store.get_port_allocation("proj", "voice").unwrap().is_none());
    assert_eq!(
        store
            .list_port_allocations_for_project("proj2")
            .unwrap()
            .len(),
        1
    );

    // Reuse quarantine: record → read → prune.
    assert!(store.get_port_quarantine(20001).unwrap().is_none());
    store.quarantine_port(20001, 1_000_000).unwrap();
    assert_eq!(store.get_port_quarantine(20001).unwrap(), Some(1_000_000));
    assert_eq!(
        store.list_port_quarantine().unwrap(),
        vec![(20001, 1_000_000)]
    );
    assert!(store.unquarantine_port(20001).unwrap());
    assert!(store.get_port_quarantine(20001).unwrap().is_none());
}
