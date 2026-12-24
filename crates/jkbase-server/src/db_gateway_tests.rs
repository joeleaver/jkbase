//! The app→DB gateway: who a source address is, what the agent is shown, and which bytes are free.

use super::*;
use jkbase_control::store::VmAllocation;

#[test]
fn only_the_app_dials_the_db() {
    for (vm, dials) in [("foo", true), ("foo.db", false)] {
        assert_eq!(dials_db(vm_identity::split_vm_id(vm).1), dials, "{vm}");
    }
}

fn alloc(project_id: &str, ip: &str) -> VmAllocation {
    alloc_on(project_id, ip, "")
}
fn alloc_on(project_id: &str, ip: &str, host_id: &str) -> VmAllocation {
    VmAllocation {
        project_id: project_id.to_string(),
        ip: ip.to_string(),
        tap_device: "tap0".to_string(),
        mac: "AA:FC:00:00:00:02".to_string(),
        host_id: host_id.to_string(),
        placement_epoch: 0,
        held_since: None,
    }
}

#[test]
fn project_for_ip_exact_match_only() {
    let allocs = vec![
        alloc("foo", "172.16.0.2"),
        alloc("bar", "172.16.0.3"),
        // A dedicated project's DB VM alloc carries the `.db` id — present but only ever
        // matched by the DB VM's own (non-proxying) source IP.
        alloc("foo.db", "172.16.0.4"),
    ];

    // The app VM's source IP resolves to the BASE project id.
    assert_eq!(
        project_for_ip_in(&allocs, "172.16.0.2".parse().unwrap(), "h").as_deref(),
        Some("foo")
    );
    assert_eq!(
        project_for_ip_in(&allocs, "172.16.0.3".parse().unwrap(), "h").as_deref(),
        Some("bar")
    );
    // The `.db` IP maps to `foo.db` (which has no splice secret of its own → the caller drops).
    assert_eq!(
        project_for_ip_in(&allocs, "172.16.0.4".parse().unwrap(), "h").as_deref(),
        Some("foo.db")
    );
    // An IP with no allocation (churn window / spoof attempt the source-guard already blocks)
    // maps to nothing → the caller drops the connection.
    assert_eq!(
        project_for_ip_in(&allocs, "172.16.0.9".parse().unwrap(), "h"),
        None
    );
    // No prefix/substring confusion: `172.16.0.2` must not match `172.16.0.20`-style entries.
    let allocs2 = vec![alloc("wide", "172.16.0.20")];
    assert_eq!(
        project_for_ip_in(&allocs2, "172.16.0.2".parse().unwrap(), "h"),
        None
    );
}

#[test]
fn project_for_ip_filters_by_host_id() {
    // [R3] Under HA two hosts legitimately hold the SAME IP on their own islands. The gateway
    // on host Y must resolve its guest's IP to Y's project, NEVER X's foreign project.
    let allocs = vec![
        alloc_on("projX", "172.16.0.5", "hostX"),
        alloc_on("projY", "172.16.0.5", "hostY"),
    ];
    assert_eq!(
        project_for_ip_in(&allocs, "172.16.0.5".parse().unwrap(), "hostY").as_deref(),
        Some("projY"),
        "must pick THIS host's project, not the foreign host's colliding IP"
    );
    assert_eq!(
        project_for_ip_in(&allocs, "172.16.0.5".parse().unwrap(), "hostX").as_deref(),
        Some("projX")
    );
    // An empty host_id (single-node / pre-HA) always matches — the historical behavior.
    let legacy = vec![alloc_on("legacy", "172.16.0.6", "")];
    assert_eq!(
        project_for_ip_in(&legacy, "172.16.0.6".parse().unwrap(), "hostZ").as_deref(),
        Some("legacy")
    );
}

/// What the gateway hands a splice secret to: the sole allocation on this host claiming the
/// source address. A stale row beside the live one (or any duplicate) must reach NO project's
/// database, never whichever row sorts first.
#[test]
fn gateway_identity_refuses_an_address_two_allocations_claim() {
    let path = std::env::temp_dir().join(format!("jkdbgw-sole-{}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = Store::open(&path).unwrap();
    for a in [
        alloc_on("victim", "172.16.0.2", "h"),
        alloc_on("attacker", "172.16.0.2", "h"),
        alloc_on("solo", "172.16.0.3", "h"),
        alloc_on("peer", "172.16.0.3", "elsewhere"),
    ] {
        store.save_vm_allocation(&a).unwrap();
    }
    let peer = |ip: &str| project_for_peer(&store, ip.parse().unwrap(), "h");
    assert_eq!(peer("172.16.0.2"), None, "a shared address names nobody");
    assert_eq!(peer("172.16.0.3").as_deref(), Some("solo"));
    assert_eq!(peer("172.16.0.4"), None);
    let _ = std::fs::remove_file(path);
}

#[test]
fn ip_rate_limiter_throttles_a_flood_and_refills() {
    let lim = IpRateLimiter::new(10.0, 3.0); // 10/s steady, burst 3
    let ip: IpAddr = "172.16.0.7".parse().unwrap();
    let t0 = Instant::now();
    // Burst of 3 is admitted instantly; the 4th (same instant) is refused.
    assert!(lim.allow(ip, t0));
    assert!(lim.allow(ip, t0));
    assert!(lim.allow(ip, t0));
    assert!(!lim.allow(ip, t0), "burst exhausted → throttled");
    // After 1s, 10 tokens refill (capped at burst=3) → admits again.
    let t1 = t0 + Duration::from_secs(1);
    assert!(lim.allow(ip, t1));
    // A different source IP has its own bucket.
    let other: IpAddr = "172.16.0.8".parse().unwrap();
    assert!(lim.allow(other, t0));
}

/// The bytes an app exchanges through the gateway are its own database's only if they went to
/// that database's VM: then both VMs' rows get them, once each and in their own directions.
#[tokio::test]
async fn only_traffic_with_the_projects_own_database_vm_is_free() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const ASKED: u64 = 40_000;
    const ANSWERED: u64 = 90_000;
    // The VM the wake reaches, the project's database VM, whether neighbour entries can be pinned.
    for (reached, own, pinned, free) in [
        ("127.0.0.2", Some("127.0.0.2"), true, true),
        ("127.0.0.2", Some("127.0.0.3"), true, false),
        ("127.0.0.2", None, true, false),
        ("127.0.0.2", Some("127.0.0.2"), false, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.redb")).unwrap();
        let on_lo = |id: &str, ip: &str| VmAllocation {
            tap_device: "lo".to_string(),
            ..alloc(id, ip)
        };
        store
            .save_vm_allocation(&on_lo("app", "127.0.0.1"))
            .unwrap();
        if let Some(ip) = own {
            store.save_vm_allocation(&on_lo("app.db", ip)).unwrap();
        }
        store.set_db_splice_secret("app", "s").unwrap();

        let agent = TcpListener::bind((reached, 0)).await.unwrap();
        let backend_port = agent.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = agent.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(s.read_u8().await.unwrap());
            }
            let upgraded = b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\nupgrade: jkbase-db\r\n\r\n";
            s.write_all(upgraded).await.unwrap();
            s.read_exact(&mut vec![0; ASKED as usize]).await.unwrap();
            s.write_all(&vec![1; ANSWERED as usize]).await.unwrap();
            let _ = s.read(&mut [0]).await;
        });
        let wake: DbWakeCallback = Arc::new(move |_| {
            Box::pin(async move {
                Ok(jkbase_proxy::DbReach {
                    vm_ip: reached.to_string(),
                    splice_secret: "s".to_string(),
                })
            })
        });
        let own_db = OwnDbTraffic::for_test(move |_, _| {
            pinned
                .then_some(())
                .ok_or(std::io::ErrorKind::PermissionDenied.into())
        });
        let gw = Gateway {
            store,
            wake,
            registry: DbRelayRegistry::new(),
            host_id: String::new(),
            global: Arc::new(Semaphore::new(1)),
            rate: IpRateLimiter::new(PER_IP_RATE_PER_SEC, PER_IP_BURST),
            backend_port,
            own_db: own_db.clone(),
        };
        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut app = TcpStream::connect(front.local_addr().unwrap())
            .await
            .unwrap();
        let (guest, peer) = front.accept().await.unwrap();
        let relay = tokio::spawn(async move { gw.handle(guest, peer.ip(), 4200).await });
        app.write_all(&vec![0; ASKED as usize]).await.unwrap();
        app.read_exact(&mut vec![0; ANSWERED as usize])
            .await
            .unwrap();
        drop(app);
        relay.await.unwrap().unwrap();

        let moved = own_db.take();
        if !free {
            assert!(moved.is_empty(), "{own:?}: {moved:?}");
            continue;
        }
        // Beside the payload: the upgrade's few hundred bytes, on the database's side only.
        let near = |n: u64, want: u64, more: u64| (want..=want + more).contains(&n);
        assert_eq!(moved.len(), 2);
        let (app, db) = (moved[&("app".into(), 1)], moved[&("app.db".into(), 1)]);
        assert!(
            near(app.rx, ASKED, 1) && near(app.tx, ANSWERED, 2),
            "{app:?}"
        );
        assert!(
            near(db.tx, ASKED, 600) && near(db.rx, ANSWERED, 600),
            "{db:?}"
        );
        assert!(own_db.take().is_empty());
    }
}

/// A wake can be a deploy, which rotates the splice secret: the agent then knows only the new.
#[tokio::test]
async fn the_agent_is_shown_the_secret_of_after_the_wake() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("c.redb")).unwrap();
    store
        .save_vm_allocation(&alloc("app", "127.0.0.1"))
        .unwrap();
    store.set_db_splice_secret("app", "before").unwrap();

    let agent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = agent.local_addr().unwrap().port();
    let shown = tokio::spawn(async move {
        let (mut s, _) = agent.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let refused = b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
        s.write_all(refused).await.unwrap();
        String::from_utf8(head).unwrap()
    });
    let deployed = store.clone();
    let wake: DbWakeCallback = Arc::new(move |project| {
        deployed.set_db_splice_secret(&project, "after").unwrap();
        let splice_secret = deployed.get_db_splice_secret(&project).unwrap().unwrap();
        Box::pin(async move {
            Ok(jkbase_proxy::DbReach {
                vm_ip: "127.0.0.1".to_string(),
                splice_secret,
            })
        })
    });
    let gw = Gateway {
        store,
        wake,
        registry: DbRelayRegistry::new(),
        host_id: String::new(),
        global: Arc::new(Semaphore::new(1)),
        rate: IpRateLimiter::new(PER_IP_RATE_PER_SEC, PER_IP_BURST),
        backend_port,
        own_db: Default::default(),
    };
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _app = TcpStream::connect(front.local_addr().unwrap())
        .await
        .unwrap();
    let (guest, peer) = front.accept().await.unwrap();
    assert_eq!(gw.handle(guest, peer.ip(), 4200).await, Err("agent no 101"));
    let shown = shown.await.unwrap();
    assert!(shown.contains("x-jkbase-db-secret: after\r\n"), "{shown}");
}
