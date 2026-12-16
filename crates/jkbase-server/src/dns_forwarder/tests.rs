//! Unit tests + the on-box e2e for the guest DNS forwarder.

use super::*;

/// A temp control store holding `rows` as `(vm_id, ip, host_id)` allocations, written as-is.
fn store_with(tag: &str, rows: &[(&str, &str, &str)]) -> (Store, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("jkdns-attr-{tag}-{}.redb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let store = Store::open(&path).unwrap();
    for (vm_id, ip, host_id) in rows {
        store
            .save_vm_allocation(&VmAllocation {
                project_id: (*vm_id).into(),
                ip: (*ip).into(),
                tap_device: "tap0".into(),
                mac: "AA:FC:00:00:00:02".into(),
                host_id: (*host_id).into(),
                placement_epoch: 1,
                held_since: None,
            })
            .unwrap();
    }
    (store, path)
}

/// Query attribution follows the shared source-address rule: the sole allocation on this host
/// claiming the address, and nobody when a stale row sits beside the live one.
#[test]
fn attribution_names_the_sole_claimant_and_nobody_for_a_shared_address() {
    let (store, path) = store_with(
        "sole",
        &[
            ("live", "172.16.0.2", "h"),
            ("stale", "172.16.0.3", "h"),
            ("other", "172.16.0.3", "h"),
            ("peer", "172.16.0.2", "elsewhere"),
        ],
    );
    let fw = Forwarder::new(
        store,
        "h".into(),
        "127.0.0.1:53".parse().unwrap(),
        "172.16.0.1",
    );
    assert_eq!(
        fw.project_for("172.16.0.2".parse().unwrap()).as_deref(),
        Some("live")
    );
    assert_eq!(fw.project_for("172.16.0.3".parse().unwrap()), None);
    assert_eq!(fw.project_for("172.16.0.9".parse().unwrap()), None);
    let _ = std::fs::remove_file(path);
}

/// Build a minimal DNS query datagram for `name` (A/IN), id `0xABCD`. Splits on `.` into labels.
fn query(name: &str) -> Vec<u8> {
    let mut q = vec![0xAB, 0xCD, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0, 1, 0, 1]); // QTYPE=A, QCLASS=IN
    q
}

/// Build a query whose QNAME is a SINGLE label with the given raw bytes (which may contain a
/// `.`), to exercise the cache-key collision case.
fn query_single_label(label: &[u8]) -> Vec<u8> {
    let mut q = vec![0xAB, 0xCD, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    q.push(label.len() as u8);
    q.extend_from_slice(label);
    q.push(0);
    q.extend_from_slice(&[0, 1, 0, 1]);
    q
}

/// Build a minimal A response: echo the query's id + question, one A RR with the given ttl.
fn a_response(q: &[u8], ip: [u8; 4], ttl: u32, rcode: u8, tc: bool) -> Vec<u8> {
    let mut i = 12usize;
    while q[i] != 0 {
        i += 1 + q[i] as usize;
    }
    let q_end = i + 1 + 4;
    let mut r = Vec::new();
    r.extend_from_slice(&q[0..2]); // id
    r.push(0x84 | (if tc { 0x02 } else { 0 })); // QR=1, AA=1, TC?
    r.push(rcode);
    r.extend_from_slice(&[0, 1]); // QDCOUNT
    r.extend_from_slice(&[0, 1]); // ANCOUNT
    r.extend_from_slice(&[0, 0, 0, 0]); // NS, AR
    r.extend_from_slice(&q[12..q_end]); // question (echoed)
    r.extend_from_slice(&[0xc0, 0x0c]); // name ptr
    r.extend_from_slice(&[0, 1, 0, 1]); // TYPE=A CLASS=IN
    r.extend_from_slice(&ttl.to_be_bytes());
    r.extend_from_slice(&[0, 4]); // RDLENGTH
    r.extend_from_slice(&ip);
    r
}

fn parse(q: &[u8]) -> Question {
    parse_question(q).unwrap()
}

#[test]
fn parse_question_basic() {
    let p = parse(&query("example.com"));
    assert_eq!(p.name, "example.com");
    assert_eq!(p.qtype, 1);
    assert_eq!(p.qclass, 1);
    assert_eq!(p.end, query("example.com").len());
}

#[test]
fn parse_question_lowercases() {
    assert_eq!(parse(&query("EXample.COM")).name, "example.com");
}

#[test]
fn parse_question_rejects_truncated() {
    let q = query("example.com");
    assert!(parse_question(&q[..q.len() - 2]).is_none());
    assert!(parse_question(&q[..15]).is_none());
    assert!(parse_question(&[0u8; 8]).is_none());
}

#[test]
fn parse_question_rejects_compression_pointer() {
    let mut q = vec![0xAB, 0xCD, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    q.extend_from_slice(&[0xC0, 0x0C]);
    q.extend_from_slice(&[0, 1, 0, 1]);
    assert!(parse_question(&q).is_none());
}

#[test]
fn parse_question_rejects_oversized_label() {
    let mut q = vec![0xAB, 0xCD, 0x01, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
    q.push(64);
    q.extend_from_slice(&[b'a'; 64]);
    q.push(0);
    q.extend_from_slice(&[0, 1, 0, 1]);
    assert!(parse_question(&q).is_none());
}

#[test]
fn src_in_prefix_only_bridge_v4() {
    let p = [172, 16, 0];
    assert!(src_in_prefix("172.16.0.2".parse().unwrap(), p));
    assert!(src_in_prefix("172.16.0.254".parse().unwrap(), p));
    assert!(!src_in_prefix("172.16.1.2".parse().unwrap(), p));
    assert!(!src_in_prefix("10.0.0.1".parse().unwrap(), p));
    assert!(!src_in_prefix("127.0.0.1".parse().unwrap(), p));
    assert!(!src_in_prefix("::1".parse().unwrap(), p));
    // A different bind prefix serves a different /24.
    assert!(src_in_prefix("10.77.0.5".parse().unwrap(), [10, 77, 0]));
}

#[test]
fn upstream_discovery_skips_self_and_v6_falls_back() {
    let self_ip: IpAddr = "172.16.0.1".parse().unwrap();
    let c = "nameserver 172.16.0.1\nnameserver ::1\nnameserver 127.0.0.53\n";
    assert_eq!(
        upstream_from_resolv(c, self_ip).unwrap(),
        "127.0.0.53:53".parse().unwrap()
    );
    assert_eq!(
        upstream_from_resolv("nameserver 10.0.0.53\n", self_ip).unwrap(),
        "10.0.0.53:53".parse().unwrap()
    );
    assert!(upstream_from_resolv("# empty\nnameserver 172.16.0.1\n", self_ip).is_none());
}

#[test]
fn cache_key_is_collision_free_across_dot_boundary() {
    // Two DIFFERENT wire questions that a naive dotted-string key would collide: the multi-label
    // name a.b vs a single label whose bytes are "a.b". Their qnames stringify identically...
    let q_multi = query("a.b");
    let q_single = query_single_label(b"a.b");
    assert_eq!(parse(&q_multi).name, parse(&q_single).name); // both "a.b" as a string
    // ...but the raw-wire cache keys MUST differ (else cross-tenant cache poisoning).
    let k_multi = qkey(&q_multi, parse(&q_multi).end);
    let k_single = qkey(&q_single, parse(&q_single).end);
    assert_ne!(k_multi, k_single);
}

#[test]
fn cache_roundtrips_and_serve_rewrites_question_and_id() {
    let q = query("cache.test");
    let resp = a_response(&q, [93, 184, 216, 34], 30, 0, false);
    let cache = DnsCache::new();
    let key = qkey(&q, parse(&q).end);
    assert!(cache.get(&key).is_none());
    cache.maybe_insert(key.clone(), &resp);
    let cached = cache.get(&key).expect("cached");
    // A new query for the same name but different id + case: the served bytes must carry the new
    // id and echo the requester's exact (upper-case) question.
    let q2 = {
        let mut v = query("CACHE.test");
        v[0] = 0x11;
        v[1] = 0x22;
        v
    };
    let out = serve_from_cache(&cached, &q2, parse(&q2).end);
    assert_eq!(&out[0..2], &[0x11, 0x22]); // grafted id
    let q2end = parse(&q2).end;
    assert_eq!(&out[12..q2end], &q2[12..q2end]); // question rewritten to requester's exact bytes
    assert_eq!(&out[out.len() - 4..], &[93, 184, 216, 34]); // answer preserved
}

#[test]
fn cache_refuses_truncated_and_servfail() {
    let q = query("bad.test");
    let cache = DnsCache::new();
    let key = qkey(&q, parse(&q).end);
    cache.maybe_insert(key.clone(), &a_response(&q, [1, 2, 3, 4], 30, 0, true)); // TC=1
    assert!(cache.get(&key).is_none());
    cache.maybe_insert(key.clone(), &a_response(&q, [1, 2, 3, 4], 30, 2, false)); // SERVFAIL
    assert!(cache.get(&key).is_none());
}

#[tokio::test]
async fn upstream_udp_relays_verbatim() {
    let up = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let up_addr = up.local_addr().unwrap();
    tokio::spawn(async move {
        let mut b = vec![0u8; MAX_UDP];
        let (n, peer) = up.recv_from(&mut b).await.unwrap();
        let resp = a_response(&b[..n], [203, 0, 113, 5], 42, 0, false);
        up.send_to(&resp, peer).await.unwrap();
    });
    let q = query("relay.test");
    let resp = upstream_udp(up_addr, &q).await.expect("relayed");
    assert_eq!(&resp[0..2], &q[0..2]);
    assert_eq!(resp[2] & 0x80, 0x80);
    assert_eq!(&resp[resp.len() - 4..], &[203, 0, 113, 5]);
}

#[tokio::test]
async fn upstream_udp_times_out_on_silent_upstream() {
    let dead: SocketAddr = "127.0.0.1:9".parse().unwrap();
    assert!(upstream_udp(dead, &query("timeout.test")).await.is_none());
}

/// On-box e2e: the REAL forwarder resolving a REAL guest's query. A veth pair puts a "guest" in
/// its own netns (10.77.0.2, ingress on a real veth with an in-`/24` source, exactly like a VM on
/// the bridge); the forwarder binds 10.77.0.1:53 and relays to the host's own resolver. We drive
/// it two ways: `dig` straight at the forwarder (bind + src-fence + relay), and glibc `getent`
/// through a netns `resolv.conf` — the EXACT `getaddrinfo` path TeamSpeak stalled on with
/// EAI_AGAIN. 10.77.0.0/24 (not 172.16.0.0/24) so it never fights the box's systemd-resolved.
/// Run: `sudo -E env JKB_ONBOX_DNS=1 cargo test -p jkbase-server dns_forwarder_on_box_e2e -- --ignored --nocapture`
#[tokio::test]
#[ignore = "on-box dns e2e: needs root + ip/netns/dig/getent + a working host resolver; set JKB_ONBOX_DNS=1"]
async fn dns_forwarder_on_box_e2e() {
    use tokio::process::Command;
    if std::env::var("JKB_ONBOX_DNS").is_err() {
        eprintln!("skip: set JKB_ONBOX_DNS=1 (needs root; creates a netns + veth)");
        return;
    }
    async fn run(cmd: &str, args: &[&str]) -> (bool, String) {
        match Command::new(cmd).args(args).output().await {
            Ok(o) => (
                o.status.success(),
                String::from_utf8_lossy(&o.stdout).into_owned(),
            ),
            Err(e) => (false, e.to_string()),
        }
    }

    let (ns, veth_h, veth_g) = ("jkdnsg", "jkdns-h", "jkdns-g");
    let (host_ip, guest_ip) = ("10.77.0.1", "10.77.0.2");

    // Clean any leftovers, then build the topology.
    let _ = run("ip", &["netns", "del", ns]).await;
    let _ = run("ip", &["link", "del", veth_h]).await;
    run("ip", &["netns", "add", ns]).await;
    run(
        "ip",
        &[
            "link", "add", veth_h, "type", "veth", "peer", "name", veth_g,
        ],
    )
    .await;
    run("ip", &["link", "set", veth_g, "netns", ns]).await;
    run(
        "ip",
        &["addr", "add", &format!("{host_ip}/24"), "dev", veth_h],
    )
    .await;
    run("ip", &["link", "set", veth_h, "up"]).await;
    run(
        "ip",
        &[
            "-n",
            ns,
            "addr",
            "add",
            &format!("{guest_ip}/24"),
            "dev",
            veth_g,
        ],
    )
    .await;
    run("ip", &["-n", ns, "link", "set", veth_g, "up"]).await;
    run("ip", &["-n", ns, "link", "set", "lo", "up"]).await;

    // netns resolv.conf → the forwarder, so glibc getaddrinfo (the TS3 path) uses it.
    let _ = std::fs::create_dir_all(format!("/etc/netns/{ns}"));
    let _ = std::fs::write(
        format!("/etc/netns/{ns}/resolv.conf"),
        format!("nameserver {host_ip}\noptions timeout:2 attempts:2\n"),
    );

    // The real forwarder: bind 10.77.0.1:53, relay to the host's own resolver (127.0.0.53).
    let store = Store::open(&std::env::temp_dir().join("jkdns-e2e.redb")).expect("open store");
    let _ = store.save_vm_allocation(&jkbase_control::store::VmAllocation {
        project_id: "dnse2e".into(),
        ip: guest_ip.into(),
        tap_device: veth_g.into(),
        mac: "AA:FC:00:00:77:02".into(),
        host_id: String::new(),
        placement_epoch: 0,
        held_since: None,
    });
    let upstream = discover_upstream();
    eprintln!("forwarder upstream = {upstream}");
    let fw = tokio::spawn(serve_on(store, String::new(), host_ip, 53, upstream));
    tokio::time::sleep(Duration::from_millis(800)).await; // let both listeners bind

    // (1) dig straight at the forwarder — proves bind + src-fence + relay.
    let (_dig_ok, dig_out) = run(
        "ip",
        &[
            "netns",
            "exec",
            ns,
            "dig",
            &format!("@{host_ip}"),
            "example.com",
            "A",
            "+short",
            "+time=3",
            "+tries=2",
        ],
    )
    .await;
    // (2) glibc getaddrinfo via the netns resolv.conf — the exact TS3 EAI_AGAIN path.
    let (ge_ok, ge_out) = run(
        "ip",
        &["netns", "exec", ns, "getent", "hosts", "example.com"],
    )
    .await;

    // Teardown BEFORE asserting so cleanup always runs.
    fw.abort();
    let _ = std::fs::remove_file(format!("/etc/netns/{ns}/resolv.conf"));
    let _ = std::fs::remove_dir(format!("/etc/netns/{ns}"));
    let _ = run("ip", &["netns", "del", ns]).await;
    let _ = run("ip", &["link", "del", veth_h]).await;

    eprintln!("dig +short:\n{dig_out}\ngetent hosts: ok={ge_ok} {ge_out}");
    let is_ipv4 =
        |l: &str| l.split('.').filter(|o| o.parse::<u8>().is_ok()).count() == 4 && !l.is_empty();
    assert!(
        dig_out.lines().map(str::trim).any(is_ipv4),
        "forwarder did not resolve example.com via dig: {dig_out:?}"
    );
    assert!(
        ge_ok && !ge_out.trim().is_empty(),
        "glibc getaddrinfo failed through the forwarder: ok={ge_ok} out={ge_out:?}"
    );
}
