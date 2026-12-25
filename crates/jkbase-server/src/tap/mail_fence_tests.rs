use super::*;

const OCTET: u8 = 7;

fn me() -> Slot {
    Slot::new(OCTET)
}

/// A packet as both layers see it. `host_opened`: conntrack's view of an established connection,
/// `None` for the first packet of one.
#[derive(Clone, Copy, Debug)]
struct Packet {
    mac: &'static str,
    ether: &'static str,
    /// Of ARP too, where it and `arp_mac` are the sender it claims.
    src: &'static str,
    arp_mac: &'static str,
    dst: &'static str,
    proto: &'static str,
    dport: u16,
    host_opened: Option<bool>,
    /// The device iptables sees it come in by.
    input: &'static str,
}

const MAC: &str = "AA:FC:00:00:00:07";

/// What the guest sends first.
const NEW: Packet = Packet {
    mac: MAC,
    ether: "IPv4",
    src: "172.16.0.7",
    arp_mac: MAC,
    dst: HOST,
    proto: "tcp",
    dport: 587,
    host_opened: None,
    input: BRIDGE,
};
const ARP: Packet = Packet {
    ether: "ARP",
    proto: "",
    dport: 0,
    ..NEW
};

/// Walk `rules` as the kernel does; `true` = not dropped. An option this doesn't know is a panic.
fn passes(rules: &[Rule], p: Packet) -> bool {
    for r in rules {
        let mut words = r.iter().map(String::as_str);
        let (mut hit, mut target) = (true, "");
        while let Some(option) = words.next() {
            let value = words.next().expect("every option has a value");
            hit &= match option {
                "-s" if value.contains(':') => value == p.mac,
                "-s" | "--ip-src" => p.ether == "IPv4" && value == p.src,
                "-d" | "--ip-dst" => p.ether == "IPv4" && value == p.dst,
                "--arp-ip-src" => p.ether == "ARP" && value == p.src,
                "--arp-mac-src" => p.ether == "ARP" && value == p.arp_mac,
                "-i" => value == p.input,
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

/// ebtables sees the port a frame comes in by.
fn l2_passes(p: Packet) -> bool {
    passes(&l2(&me()), Packet { input: "tap5", ..p })
}

fn reaches_host(p: Packet) -> bool {
    l2_passes(p) && (p.ether != "IPv4" || passes(&to_host(&me()), p))
}

#[test]
fn it_reaches_the_submission_port_and_answers_the_host() {
    assert!(reaches_host(NEW));
    assert!(reaches_host(Packet {
        dport: 40_123,
        host_opened: Some(true),
        ..NEW
    }));
    assert!(reaches_host(ARP));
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
    assert!(!passes(&to_host(&me()), Packet { dport: 53, ..udp }));
}

/// By this layer alone: nothing else checks who it says it is.
#[test]
fn it_sends_as_nobody_else() {
    let (other_mac, other_ip) = ("AA:FC:00:00:00:08", "172.16.0.8");
    let reply = Packet {
        host_opened: Some(true),
        ..NEW
    };
    for p in [NEW, reply, ARP] {
        assert!(l2_passes(p), "{p:?}");
        for spoofed in [
            Packet {
                mac: other_mac,
                ..p
            },
            Packet { src: other_ip, ..p },
            Packet { src: HOST, ..p },
        ] {
            assert!(!l2_passes(spoofed), "{spoofed:?}");
        }
    }
    assert!(!l2_passes(Packet {
        arp_mac: other_mac,
        ..ARP
    }));
}

/// What skips the bridge, and with it the layer below: from any address, to anywhere.
#[test]
fn nothing_comes_in_by_the_tap_itself() {
    for src in ["172.16.0.7", "172.16.0.8", HOST] {
        for host_opened in [None, Some(true)] {
            let p = Packet {
                src,
                host_opened,
                input: "tap5",
                ..NEW
            };
            assert!(!passes(&to_host(&me()), p), "{p:?}");
            assert!(!passes(&through(&me()), p), "{p:?}");
        }
    }
    // Those of another slot's TAP are for that slot's rules, or for none.
    let other = Packet {
        src: "172.16.0.70",
        input: "tap50",
        ..NEW
    };
    assert!(passes(&to_host(&me()), other) && passes(&through(&me()), other));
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
            assert!(!passes(&through(&me()), out), "{out:?}");
            assert!(!l2_passes(out), "{out:?}");
            let back = Packet {
                src: dst,
                dst: "172.16.0.7",
                input: "eth0",
                ..out
            };
            assert!(!passes(&through(&me()), back), "{back:?}");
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
    assert!(passes(&to_host(&me()), other));
    assert!(passes(&through(&me()), other));
    let input = "tap50";
    assert!(passes(&l2(&me()), Packet { input, ..other }));
}

/// As iptables 1.8 prints them: its own order, addresses with `/32`.
#[test]
fn what_iptables_lists_is_recognised() {
    let printed = "-P INPUT ACCEPT\n-N JKMAILFW\n-A INPUT -j JKMAILFW\n\
        -A JKMAILFW -i tap5 -j DROP\n\
        -A JKMAILFW -s 172.16.0.7/32 -d 172.16.0.1/32 -i jkbr0 -p tcp -m tcp --dport 587 -j RETURN\n\
        -A JKMAILFW -s 172.16.0.7/32 -i jkbr0 -p tcp -m conntrack --ctstate ESTABLISHED --ctdir REPLY -j RETURN\n\
        -A JKMAILFW -s 172.16.0.70/32 -i jkbr0 -j DROP\n\
        -A JKMAILFW -s 172.16.0.7/32 -i jkbr0 -j DROP\n";
    let have = listed(printed, Some(TO_HOST));
    assert!(whole(&have, &me(), to_host), "{have:?}");
    assert_eq!(places(&have, |_, r| me().named_in(r)), [5, 3, 2, 1]);
    let hook = |printed: &str| listed(printed, Some("INPUT"));
    assert!(hooked_first(&hook(printed), &jump(TO_HOST)));
    let behind = printed.replace("-A INPUT", "-A INPUT -j ACCEPT\n-A INPUT");
    assert!(!hooked_first(&hook(&behind), &jump(TO_HOST)));
}

/// As ebtables prints them (iptables 1.8.11, `nft-bridge.c`, `libebt_arp.c`, `libebt_ip.c`): the
/// protocol, the MAC in small letters, the port, then what the matches say.
#[test]
fn what_ebtables_lists_is_recognised() {
    let printed = "Bridge table: nat\n\nBridge chain: JKMAIL_L2, entries: 4, policy: RETURN\n\
        -p ARP -s aa:fc:00:00:00:07 -i tap5 --arp-ip-src 172.16.0.7 --arp-mac-src aa:fc:00:00:00:07  -j RETURN \n\
        -p IPv4 -s aa:fc:00:00:00:07 -i tap5 --ip-src 172.16.0.7 --ip-dst 172.16.0.1 --ip-proto tcp -j RETURN \n\
        -i tap50 -j DROP \n-i tap5 -j DROP \n";
    assert!(has_l2_chain(printed));
    let is_it = |printed: &str| whole(&listed(printed, None), &me(), l2);
    assert!(is_it(printed));
    // Other versions.
    assert!(is_it(
        &printed.replace("aa:fc:00:00:00:07", "aa:fc:0:0:0:7")
    ));
    assert!(is_it(&printed.replace("IPv4", "0x0800")));
    for (pin, other) in [
        ("-s aa:fc:00:00:00:07", "-s aa:fc:00:00:00:08"),
        ("-s aa:fc:00:00:00:07 ", ""),
        ("--ip-src 172.16.0.7 ", ""),
        ("--arp-ip-src 172.16.0.7 ", ""),
        ("--arp-mac-src aa:fc:00:00:00:07 ", ""),
        ("--ip-src", "! --ip-src"),
    ] {
        assert!(!is_it(&printed.replace(pin, other)), "{pin}");
    }
}

/// As ebtables-save 1.8.11 printed them, whatever `-L` said of the policy.
#[test]
fn only_a_chain_that_returns_is_the_fences() {
    let printed = "# Generated by ebtables-save v1.8.11 (nf_tables) on Thu Dec 24 18:45:00 2026\n\
        *filter\n:INPUT ACCEPT\n:JKMAIL_L2 DROP\n*nat\n:PREROUTING ACCEPT\n:JKMAIL_L2 RETURN\n\
        -A PREROUTING -j JKMAIL_L2\n-A JKMAIL_L2 -i tap5 -j DROP\n";
    assert!(l2_returns(printed));
    for policy in ["ACCEPT", "DROP"] {
        let other = printed.replace("JKMAIL_L2 RETURN", &format!("JKMAIL_L2 {policy}"));
        assert!(!l2_returns(&other), "{policy}");
    }
    // Another table's chain of the name says nothing of this one.
    let filter = printed.replace("*filter", "*x").replace("*nat", "*filter");
    assert!(!l2_returns(&filter.replace("*x", "*nat")));
    assert!(!l2_returns(""));
}

/// Any rule missing, moved, doubled or negated is not the fence.
#[test]
fn a_fence_that_differs_is_not_taken_for_one() {
    let want = to_host(&me());
    let is_it = |rules: &[Rule]| whole(rules, &me(), to_host);
    assert!(is_it(&want));
    for i in 0..want.len() {
        let mut less = want.clone();
        less.remove(i);
        assert!(!is_it(&less), "without {i}");
    }
    let mut moved = want.clone();
    moved.rotate_right(1);
    let doubled = [want.clone(), want.clone()].concat();
    let mut negated = want.clone();
    negated[1].insert(4, "!".into());
    for other in [moved, doubled, negated] {
        assert!(!is_it(&other), "{other:?}");
    }
}

/// A rule that names no slot, or isn't what its slot has, and what a repair then removes.
#[test]
fn a_rule_that_is_no_slots_is_not_the_fence() {
    let other = Slot::new(8);
    for (rules, foreign) in [
        (to_host as fn(&Slot) -> _, "-j RETURN"),
        (to_host, "-s 172.16.0.8 -j RETURN"),
        (to_host, "! -s 172.16.0.8 -j ACCEPT"),
        (through, "-i jkbr0 -j ACCEPT"),
        (l2, "-j RETURN"),
        (l2, "-i tap6 -j RETURN"),
        (l2, "! -i tap9 -j ACCEPT"),
    ] {
        let good = [rules(&other), rules(&me())].concat();
        assert!(whole(&good, &me(), rules), "another slot's are no harm");
        for at in 0..=good.len() {
            let mut have = good.clone();
            have.insert(at, rule(foreign));
            assert!(!whole(&have, &me(), rules), "{foreign} at {at}");
            // As `put_up` does.
            let mut have = [rules(&me()), have].concat();
            for n in stale(&have, &me(), rules) {
                have.remove(n - 1);
            }
            assert!(whole(&have, &me(), rules), "{foreign} at {at}: {have:?}");
            assert!(whole(&have, &other, rules), "the other's stay");
        }
    }
}

/// A host that never ran a mail VM starts others without its tables; a slot that had one doesn't.
#[test]
fn only_a_slot_a_mail_vm_had_needs_the_listing() {
    let fails = || Err(anyhow::anyhow!("no such table"));
    assert_eq!(readable(fails(), false).unwrap(), None);
    assert!(readable(fails(), true).is_err());
    assert_eq!(readable(Ok("x".into()), false).unwrap().unwrap(), "x");

    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("slots");
    assert!(!notes::may_have(&notes, 7));
    notes::write(&notes, 7).unwrap();
    notes::write(&notes, 7).unwrap();
    assert!(notes::may_have(&notes, 7) && !notes::may_have(&notes, 8));
    notes::remove(&notes, 7).unwrap();
    notes::remove(&notes, 7).unwrap();
    assert!(!notes::may_have(&notes, 7));
    // What can't be looked up may be there.
    std::fs::write(dir.path().join("file"), "").unwrap();
    assert!(notes::may_have(&dir.path().join("file"), 7));
}

#[test]
fn only_the_first_jump_stays() {
    let listing = "Bridge table: nat\n\nBridge chain: PREROUTING, entries: 4, policy: ACCEPT\n\
        -j JKMAIL_L2 \n-p IPv4 -j ACCEPT \n-j JKMAIL_L2 \n-j JKMAIL_L2 \n";
    let have = listed(listing, None);
    assert_eq!(older_jumps(&have, &jump(L2)), [4, 3]);
    assert!(older_jumps(&have[..2], &jump(L2)).is_empty());
}
