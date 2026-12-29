//! The network lease lifecycle against a fake host that keeps the JKBUILD rule set and the
//! link table. The property under test is the security one: the public-any grant (and the
//! slot) is returned on EVERY path — the seal, the exit path when the seal never ran or
//! failed, and the `Drop` safety net — and once returned, nothing of that lease touches the
//! slot again (it may already be another build's).

use super::*;
use crate::net_host::{CmdFuture, NetHost, OutputFuture};
use jkbase_egress::peers::PeerRegistry;
use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::{Mutex, Weak};

/// Emulates `ip` (links come and go), `iptables -I/-D/-C` on one chain's rule specs, and the
/// sysfs link check. Every command is logged; each `ss` also records the pool's state.
#[derive(Default)]
struct FakeHost {
    rules: Mutex<Vec<Vec<String>>>,
    links: Mutex<HashSet<String>>,
    log: Mutex<Vec<String>>,
    /// The TAP survives `ip link delete` (the seal's fail-closed case).
    sticky_links: Mutex<bool>,
    /// The pool this host serves, so an `ss` run can see how far the release has got.
    pool: Mutex<Weak<BuildNet>>,
    /// Per `ss` run: (the leased TAP was already gone, free slots at that moment).
    ss_seen: Mutex<Vec<(bool, usize)>>,
}

impl FakeHost {
    fn exec(&self, program: &str, args: &[String]) -> bool {
        self.log
            .lock()
            .unwrap()
            .push(format!("{program} {}", args.join(" ")));
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        match program {
            "ip" => match a.as_slice() {
                ["tuntap", "add", "dev", tap, ..] => {
                    self.links.lock().unwrap().insert(tap.to_string());
                    true
                }
                ["link", "delete", tap] => {
                    if !*self.sticky_links.lock().unwrap() {
                        self.links.lock().unwrap().remove(*tap);
                    }
                    true
                }
                _ => true,
            },
            "iptables" => {
                // `-w [secs] <verb> JKBUILD [pos] <spec…>`
                let mut a = &a[..];
                if a.first() == Some(&"-w") {
                    a = &a[1..];
                    if a.first().is_some_and(|x| x.parse::<u32>().is_ok()) {
                        a = &a[1..];
                    }
                }
                let (verb, rest) = (a[0], &a[2..]);
                let mut rules = self.rules.lock().unwrap();
                match verb {
                    "-I" => {
                        rules.push(rest[1..].iter().map(|s| s.to_string()).collect());
                        true
                    }
                    "-D" => match rules.iter().position(|r| r == rest) {
                        Some(i) => {
                            rules.remove(i);
                            true
                        }
                        None => false,
                    },
                    "-C" => rules.iter().any(|r| r == rest),
                    _ => panic!("unexpected iptables verb {verb}"),
                }
            }
            "sysctl" | "conntrack" => true,
            "ss" => {
                let tap_gone = !self.has_link(TAP);
                let pool = self.pool.lock().unwrap().upgrade();
                let free = pool.map_or(usize::MAX, |n| free_slots(&n));
                self.ss_seen.lock().unwrap().push((tap_gone, free));
                true
            }
            other => panic!("unexpected host command {other}"),
        }
    }

    /// Grants to the public-any port for `ip`.
    fn grants_for(&self, ip: &str) -> usize {
        let rules = self.rules.lock().unwrap();
        rules
            .iter()
            .filter(|r| r.get(1).map(String::as_str) == Some(ip))
            .count()
    }

    fn has_link(&self, tap: &str) -> bool {
        self.links.lock().unwrap().contains(tap)
    }

    fn log_len(&self) -> usize {
        self.log.lock().unwrap().len()
    }
}

impl NetHost for FakeHost {
    fn run(&self, program: &'static str, args: Vec<String>) -> CmdFuture<'_> {
        let ok = self.exec(program, &args);
        Box::pin(async move { ok })
    }
    fn output(&self, program: &'static str, _: Vec<String>) -> OutputFuture<'_> {
        panic!("a lease reads nothing, but ran {program}")
    }
    fn run_blocking(&self, program: &'static str, args: Vec<String>) -> bool {
        self.exec(program, &args)
    }
    fn link_exists(&self, dev: &str) -> bool {
        self.has_link(dev)
    }
}

/// A one-slot pool with the public-any proxy armed, so slot reuse is forced.
fn net(host: &Arc<FakeHost>) -> Arc<BuildNet> {
    let net = Arc::new(
        BuildNet::new(
            "jkbuild0".into(),
            "172.31.0.1".into(),
            3128,
            Some(3129),
            100_000,
            1,
            PeerRegistry::new(),
        )
        .with_host(host.clone()),
    );
    *host.pool.lock().unwrap() = Arc::downgrade(&net);
    net
}

fn free_slots(net: &BuildNet) -> usize {
    net.free_slots.lock().unwrap().len()
}

const IP: &str = "172.31.0.2";
const TAP: &str = "jkbld1";

#[tokio::test]
async fn a_successful_seal_returns_the_lease_and_revokes_the_grant() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    let lease = SharedLease::new(net.acquire(true).await.unwrap());
    assert_eq!(
        host.grants_for(IP),
        1,
        "a dockerfile lease is granted :3129"
    );
    assert!(host.has_link(TAP));
    assert_eq!(free_slots(&net), 0);

    // The seal action is the same whether the guest signalled fetch-complete or the host
    // force-sealed at `fetch_deadline` — the orchestrator calls this one closure for both.
    let seal = lease.seal();
    seal().await.unwrap();
    assert!(lease.is_released());
    assert!(!host.has_link(TAP), "sealed: the TAP is gone");
    assert_eq!(
        host.grants_for(IP),
        0,
        "the grant ends with the network window"
    );
    assert_eq!(
        free_slots(&net),
        1,
        "the sealed VM no longer holds its slot"
    );

    // Another build takes the slot (same TAP name, same guest IP) while the sealed VM still
    // runs. The first VM's exit path, and any repeat seal call, must not touch it.
    let next = SharedLease::new(net.acquire(true).await.unwrap());
    assert!(host.has_link(TAP));
    assert_eq!(host.grants_for(IP), 1);
    let before = host.log_len();
    lease.release().await;
    seal().await.unwrap();
    assert_eq!(
        host.log_len(),
        before,
        "a returned lease runs no host command"
    );
    assert!(host.has_link(TAP), "the next build's TAP survives");
    assert_eq!(host.grants_for(IP), 1, "the next build's grant survives");

    next.release().await;
    assert_eq!((host.grants_for(IP), free_slots(&net)), (0, 1));
}

#[tokio::test]
async fn a_failed_seal_keeps_the_lease_until_the_exit_path_returns_it() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    let lease = SharedLease::new(net.acquire(true).await.unwrap());
    *host.sticky_links.lock().unwrap() = true;
    let err = (lease.seal())().await.unwrap_err();
    assert_eq!(err.to_string(), "the build network could not be sealed");
    assert!(
        !lease.is_released(),
        "a TAP that survived is still this VM's"
    );
    assert_eq!(host.grants_for(IP), 1);
    assert_eq!(free_slots(&net), 0);

    // The VM is killed for the failed seal; the exit path then returns the lease.
    lease.release().await;
    assert!(lease.is_released());
    assert_eq!(host.grants_for(IP), 0);
    assert_eq!(free_slots(&net), 1);
}

#[tokio::test]
async fn a_vm_that_never_sealed_returns_the_lease_at_exit() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    let lease = SharedLease::new(net.acquire(true).await.unwrap());
    let _seal = lease.seal(); // configured, never called (e.g. the VM died during fetch)
    lease.release().await;
    assert!(!host.has_link(TAP));
    assert_eq!(host.grants_for(IP), 0);
    assert_eq!(free_slots(&net), 1);
}

#[tokio::test]
async fn a_dropped_lease_is_cleaned_up_by_the_safety_net() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    let lease = SharedLease::new(net.acquire(true).await.unwrap());
    let seal = lease.seal();
    // Cancellation: the build future is dropped mid-run, config (with its seal) and all.
    drop(seal);
    drop(lease);
    assert!(!host.has_link(TAP));
    assert_eq!(host.grants_for(IP), 0, "Drop revokes the grant");
    assert_eq!(free_slots(&net), 1, "Drop returns the slot");
}

#[tokio::test]
async fn a_narrow_lease_never_holds_a_grant() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    let lease = SharedLease::new(net.acquire(false).await.unwrap());
    assert_eq!(
        host.grants_for(IP),
        0,
        "non-dockerfile: no public-any grant"
    );
    (lease.seal())().await.unwrap();
    assert!(lease.is_released());
    assert_eq!(free_slots(&net), 1);
}

#[tokio::test]
async fn a_stale_grant_on_a_reused_slot_is_cleared_before_a_narrow_lease() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    // A grant left by a crashed earlier process on this slot's guest IP.
    host.rules
        .lock()
        .unwrap()
        .push(net.any_egress_rule(IP, 3129));
    let lease = SharedLease::new(net.acquire(false).await.unwrap());
    assert_eq!(host.grants_for(IP), 0);
    lease.release().await;
}

fn ip() -> IpAddr {
    IP.parse().unwrap()
}

/// The proxy side of a lease: the egress proxies serve the guest IP only while it is leased,
/// and every release path — seal, exit, `Drop` — ends that grant (aborting the IP's open
/// proxy connections), then destroys every host socket whose peer is the IP (the accept
/// backlog and orphaned closes the grant can't reach) and flushes its conntrack entries —
/// the socket kill after the TAP is gone and before the slot is back in the pool.
#[tokio::test]
async fn every_release_path_ends_the_proxy_grant_and_purges_the_ip() {
    for path in ["seal", "exit", "drop"] {
        let host = Arc::new(FakeHost::default());
        let net = net(&host);
        assert!(
            net.peers.admit_ip(ip()).is_none(),
            "{path}: an unleased IP is refused"
        );
        let lease = SharedLease::new(net.acquire(true).await.unwrap());
        let conn = net.peers.admit_ip(ip()).expect("a leased IP is served");
        match path {
            "seal" => (lease.seal())().await.unwrap(),
            "exit" => lease.release().await,
            _ => drop(lease),
        }
        assert!(
            conn.is_revoked(),
            "{path}: the open proxy connection is aborted"
        );
        assert!(
            net.peers.admit_ip(ip()).is_none(),
            "{path}: no new connection"
        );
        let log = host.log.lock().unwrap().join("\n");
        assert!(log.contains("conntrack -D -s 172.31.0.2"), "{path}: {log}");
        assert!(log.contains("conntrack -D -d 172.31.0.2"), "{path}: {log}");
        let kills: Vec<_> = log.lines().filter(|l| l.starts_with("ss ")).collect();
        assert_eq!(kills, ["ss -K dst 172.31.0.2"], "{path}: {log}");
        assert_eq!(
            *host.ss_seen.lock().unwrap(),
            [(true, 0)],
            "{path}: sockets are killed once the TAP is gone, before the slot is free"
        );
        assert_eq!(free_slots(&net), 1, "{path}: and then the slot is returned");
    }
}

/// A slot is not handed out while a proxy connection from its last holder is still open (the
/// `Drop` path returns the slot before the reset connections have closed); once it has closed,
/// the next lease gets the IP under a fresh grant the old connection was never part of.
#[tokio::test]
async fn a_slot_with_an_open_proxy_connection_is_not_reused() {
    let host = Arc::new(FakeHost::default());
    let net = net(&host);
    let lease = net.acquire(false).await.unwrap();
    let old = net.peers.admit_ip(ip()).unwrap();
    drop(lease);
    assert_eq!(free_slots(&net), 1);
    let err = net
        .acquire(false)
        .await
        .err()
        .expect("its only slot has a live connection");
    assert_eq!(err.to_string(), "build network pool exhausted");
    assert_eq!(
        free_slots(&net),
        1,
        "a refused acquire leaves the slot free"
    );

    drop(old);
    let next = SharedLease::new(net.acquire(false).await.unwrap());
    let new = net.peers.admit_ip(ip()).expect("the new holder is served");
    assert!(!new.is_revoked());
    assert_eq!(net.peers.live(ip()), 1, "only the new holder's connection");
    drop(new);
    next.release().await;
}

/// Socket destroy gates the whole build network, fail-closed: a host that has it keeps the
/// pool; one that lacks it gets no pool and a refusal naming the missing kernel option.
#[test]
fn build_networking_is_refused_without_socket_destroy() {
    let host = Arc::new(FakeHost::default());
    let pool = net(&host);
    match gate_on_socket_destroy(Arc::clone(&pool), true) {
        BuildNetwork::On(on) => assert!(Arc::ptr_eq(&on, &pool), "supported: the pool runs"),
        _ => panic!("a host that can destroy sockets keeps its build network"),
    }
    let refused = gate_on_socket_destroy(pool, false);
    assert!(
        refused.pool().is_none(),
        "unsupported: no pool, so no proxies and no leases"
    );
    match refused {
        BuildNetwork::Refused(reason) => {
            assert_eq!(reason, NO_SOCKET_DESTROY);
            assert!(reason.contains("CONFIG_INET_DIAG_DESTROY"), "{reason}");
        }
        _ => panic!("a host that can't destroy sockets must refuse build networking"),
    }
}
