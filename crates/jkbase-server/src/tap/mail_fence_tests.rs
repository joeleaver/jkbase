use super::*;

const OCTET: u8 = 7;

/// A packet as both layers see it. `host_opened`: conntrack's view of an established connection,
/// `None` for the first packet of one.
#[derive(Clone, Copy, Debug)]
struct Packet {
    ether: &'static str,
    src: &'static str,
    dst: &'static str,
    proto: &'static str,
    dport: u16,
    host_opened: Option<bool>,
}

/// What the guest sends first.
const NEW: Packet = Packet {
    ether: "IPv4",
    src: "172.16.0.7",
    dst: HOST,
    proto: "tcp",
    dport: 587,
    host_opened: None,
};

/// Walk `rules` as the kernel does; `true` = not dropped. An option this doesn't know is a panic.
fn passes(rules: &[Rule], tap: &str, p: Packet) -> bool {
    for r in rules {
        let mut words = r.iter().map(String::as_str);
        let (mut hit, mut target) = (true, "");
        while let Some(option) = words.next() {
            let value = words.next().expect("every option has a value");
            hit &= match option {
                "-s" => p.ether == "IPv4" && value == p.src,
                "-d" | "--ip-dst" => p.ether == "IPv4" && value == p.dst,
                "-i" => value == tap || value == BRIDGE,
                "-p" if ["IPv4", "ARP"].contains(&value) => value == p.ether,
                "-p" | "--ip-proto" => value == p.proto,
                "-m" => true,
                "--dport" => value == p.dport.to_string(),
                "--ctstate" => value == "ESTABLISHED" && p.host_opened.is_some(),
                "--ctdir" => value == "REPLY" && p.host_opened == Some(true),
                "-j" => {
                    target = value;
                    true
                }
                other => panic!("{other}?"),
            };
        }
        if hit {
            return target != "DROP";
        }
    }
    true
}

fn l2_passes(p: Packet) -> bool {
    passes(&l2("tap5"), "tap5", p)
}

fn reaches_host(p: Packet) -> bool {
    l2_passes(p) && (p.ether != "IPv4" || passes(&to_host("172.16.0.7"), "tap5", p))
}

#[test]
fn it_reaches_the_submission_port_and_answers_the_host() {
    assert!(reaches_host(NEW));
    assert!(reaches_host(Packet {
        dport: 40_123,
        host_opened: Some(true),
        ..NEW
    }));
    assert!(reaches_host(Packet {
        ether: "ARP",
        proto: "",
        dport: 0,
        ..NEW
    }));
}

#[test]
fn it_reaches_nothing_else_on_the_host() {
    for dport in [22, 25, 53, 80, 443, 4230, 4231, 1143] {
        assert!(!reaches_host(Packet { dport, ..NEW }), "{dport}");
    }
    let udp = Packet {
        proto: "udp",
        ..NEW
    };
    for p in [
        Packet { dport: 53, ..udp },
        Packet {
            host_opened: Some(true),
            ..udp
        },
        Packet {
            proto: "icmp",
            ..NEW
        },
        Packet {
            ether: "IPv6",
            ..NEW
        },
        // The host's public address, on 587 too.
        Packet {
            dst: "203.0.113.9",
            dport: 443,
            ..NEW
        },
        Packet {
            dst: "203.0.113.9",
            ..NEW
        },
        // Of a connection opened from the slot.
        Packet {
            dport: 443,
            host_opened: Some(false),
            ..NEW
        },
    ] {
        assert!(!reaches_host(p), "{p:?}");
    }
    // iptables alone holds, without the layer below, and refuses what only that one names.
    assert!(!passes(
        &to_host("172.16.0.7"),
        "tap5",
        Packet { dport: 53, ..udp }
    ));
}

#[test]
fn nothing_goes_through_the_host_to_or_from_it() {
    for dst in ["1.1.1.1", "169.254.169.254", "172.16.0.9"] {
        for host_opened in [None, Some(false), Some(true)] {
            let out = Packet {
                dst,
                host_opened,
                ..NEW
            };
            assert!(!passes(&through("172.16.0.7"), "tap5", out), "{out:?}");
            assert!(!l2_passes(out), "{out:?}");
            let back = Packet {
                src: dst,
                dst: "172.16.0.7",
                ..out
            };
            assert!(!passes(&through("172.16.0.7"), "eth0", back), "{back:?}");
        }
    }
}

#[test]
fn it_is_nobody_elses_fence() {
    let other = Packet {
        src: "172.16.0.70",
        dst: "1.1.1.1",
        dport: 443,
        ..NEW
    };
    assert!(passes(&to_host("172.16.0.7"), "tap50", other));
    assert!(passes(&through("172.16.0.7"), "tap50", other));
    assert!(passes(&l2("tap5"), "tap50", other));
}

fn listing(chain: &str, rules: &[Rule]) -> String {
    rules
        .iter()
        .map(|r| format!("-A {chain} {}\n", r.join(" ")))
        .collect()
}

/// As iptables 1.8 prints them: its own order, addresses with `/32`.
#[test]
fn what_iptables_lists_is_recognised() {
    let (_, ip) = slot(OCTET);
    let printed = "-P INPUT ACCEPT\n-N JKMAILFW\n-A INPUT -i jkbr0 -j JKMAILFW\n\
        -A JKMAILFW -s 172.16.0.7/32 -d 172.16.0.1/32 -i jkbr0 -p tcp -m tcp --dport 587 -j RETURN\n\
        -A JKMAILFW -s 172.16.0.7/32 -i jkbr0 -p tcp -m conntrack --ctstate ESTABLISHED --ctdir REPLY -j RETURN\n\
        -A JKMAILFW -s 172.16.0.70/32 -i jkbr0 -j DROP\n\
        -A JKMAILFW -s 172.16.0.7/32 -i jkbr0 -j DROP\n";
    let have = listed(printed, Some(TO_HOST), &ip);
    assert!(same(&have, &to_host(&ip)), "{have:?}");
    assert_eq!(places(printed, TO_HOST, &ip), [1, 2, 4]);
    let [(_, hook, jump, _), _] = l3(&ip);
    assert!(hooked_first(printed, Some(hook), &jump));
    let behind = printed.replace("-A INPUT", "-A INPUT -j ACCEPT\n-A INPUT");
    assert!(!hooked_first(&behind, Some(hook), &jump));
    assert_eq!(jumps(&behind, hook, &jump), [2]);
}

#[test]
fn what_ebtables_lists_is_recognised() {
    let printed = "Bridge table: nat\n\nBridge chain: JKMAIL_L2, entries: 4, policy: RETURN\n\
        -p ARP -i tap5 -j RETURN \n\
        -p 0x0800 -i tap5 --ip-dst 172.16.0.1 --ip-proto tcp -j RETURN \n\
        -i tap50 -j DROP \n-i tap5 -j DROP \n";
    assert!(has_l2_chain(printed));
    assert!(same(&listed(printed, None, "tap5"), &l2("tap5")));
}

/// Any rule missing, moved, doubled or negated is not the fence.
#[test]
fn a_fence_that_differs_is_not_taken_for_one() {
    let want = to_host("172.16.0.7");
    let read = |rules: &[Rule]| listed(&listing(TO_HOST, rules), Some(TO_HOST), "172.16.0.7");
    assert!(same(&read(&want), &want));
    for i in 0..want.len() {
        let mut less = want.clone();
        less.remove(i);
        assert!(!same(&read(&less), &want), "without {i}");
    }
    let mut moved = want.clone();
    moved.rotate_right(1);
    let doubled = [want.clone(), want.clone()].concat();
    let mut negated = want.clone();
    negated[0].insert(4, "!".into());
    for other in [moved, doubled, negated] {
        assert!(!same(&read(&other), &want), "{other:?}");
    }
}
