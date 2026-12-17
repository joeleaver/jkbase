#!/bin/bash
# Test for tools/setup-bridge.sh's egress policy, run against the real script inside
# throwaway network namespaces so it needs no internet and never touches the caller's
# own firewall or routes (iptables, routes and ip_forward are all per-netns).
#
#   inet  ── veth ──  host (runs setup-bridge.sh; uplink = default route)  ── jkbr0 ──  guest
#   listeners on :25 / :587 / :443    listeners on 172.16.0.1:587 / :9999            172.16.0.50
#
# Pins:
#   - P0-MAIL-1: guest → internet tcp/25 is refused (TCP reset), at once
#   - guest → internet tcp/587 and tcp/443 still connect (NAT path intact)
#   - guest → 169.254.169.254 is fenced (the existing metadata SSRF guard)
#   - mail submission (M3): guest → gateway 172.16.0.1:587 connects; another gateway port doesn't;
#     the same address from OFF the bridge (the uplink, weak-host model) is dropped, and is
#     reachable once that DROP is removed (so the check can fail)
#   - VM ↔ VM: a guest that routes a neighbour via the gateway can't get the host to forward a
#     packet back onto the bridge; without the DROP it can (so the check can fail)
#   - re-running the script adds no duplicate rules (it runs on every server start)
#
# Needs root (or passwordless sudo), iproute2, iptables and python3.
#   sudo tools/setup-bridge.test.sh
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    exec sudo -E "$0" "$@"
fi

HERE="$(cd "$(dirname "$0")" && pwd)"
SCRIPT="$HERE/setup-bridge.sh"
TAG="jkbt$$"
HOST="${TAG}h" INET="${TAG}i" GUEST="${TAG}g" PEER="${TAG}p"
INET_IP=203.0.113.10   # TEST-NET-3: a "public" address no real host will answer for
HOST_UP_IP=203.0.113.1
GUEST_IP=172.16.0.50
PEER_IP=172.16.0.51    # another tenant's VM on the same bridge
FAILS=0

cleanup() {
    for ns in "$HOST" "$INET" "$GUEST" "$PEER"; do
        ip netns pids "$ns" 2>/dev/null | xargs -r kill 2>/dev/null || true
        ip netns del "$ns" 2>/dev/null || true
    done
}
trap cleanup EXIT

pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; FAILS=$((FAILS + 1)); }

for ns in "$HOST" "$INET" "$GUEST" "$PEER"; do ip netns add "$ns"; ip -n "$ns" link set lo up; done

# host ↔ inet: the host's uplink, with its default route pointing at "the internet".
ip link add "${TAG}u0" netns "$HOST" type veth peer name "${TAG}u1" netns "$INET"
ip -n "$HOST" addr add "$HOST_UP_IP/24" dev "${TAG}u0"
ip -n "$HOST" link set "${TAG}u0" up
ip -n "$HOST" route add default via "$INET_IP"
ip -n "$INET" addr add "$INET_IP/24" dev "${TAG}u1"
ip -n "$INET" link set "${TAG}u1" up
# A route back to the bridge's subnet through the host: an uplink neighbour trying the gateway.
ip -n "$INET" route add 172.16.0.0/24 via "$HOST_UP_IP"

# The script under test, run as the host. It creates jkbr0 inside the host netns.
ip netns exec "$HOST" "$SCRIPT" >/dev/null

# guest on jkbr0.
ip link add "${TAG}g0" netns "$HOST" type veth peer name "${TAG}g1" netns "$GUEST"
ip -n "$HOST" link set "${TAG}g0" master jkbr0 up
ip -n "$GUEST" addr add "$GUEST_IP/24" dev "${TAG}g1"
ip -n "$GUEST" link set "${TAG}g1" up
ip -n "$GUEST" route add default via 172.16.0.1
# A second tenant VM. Both TAP-side ports are isolated, as tap.rs makes every runtime TAP; the
# first guest (root in its VM, so free to) routes the peer's address via the gateway — the one
# way around isolation, through the host's forwarding.
ip link add "${TAG}p0" netns "$HOST" type veth peer name "${TAG}p1" netns "$PEER"
ip -n "$HOST" link set "${TAG}p0" master jkbr0 up
ip -n "$PEER" addr add "$PEER_IP/24" dev "${TAG}p1"
ip -n "$PEER" link set "${TAG}p1" up
ip -n "$PEER" route add default via 172.16.0.1
for port in "${TAG}g0" "${TAG}p0"; do
    ip -n "$HOST" link set dev "$port" type bridge_slave isolated on
done
ip -n "$GUEST" route add "$PEER_IP/32" via 172.16.0.1

# "Internet" listeners: accept and close. One process, three ports.
ip netns exec "$INET" python3 -c '
import socket, select
ss = []
for p in (25, 587, 443):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", p)); s.listen(16); ss.append(s)
while True:
    for s in select.select(ss, [], [])[0]:
        c, _ = s.accept(); c.close()
' &
# The host's own gateway listeners: submission, and a port nothing opens for guests.
ip netns exec "$HOST" python3 -c '
import socket, select
ss = []
for p in (587, 9999):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("172.16.0.1", p)); s.listen(16); ss.append(s)
while True:
    for s in select.select(ss, [], [])[0]:
        c, _ = s.accept(); c.close()
' &
sleep 0.5

# connect <ip> <port> [netns] → prints "connected" | "refused" | "timeout"
probe() {
    ip netns exec "${3:-$GUEST}" python3 -c '
import socket, sys
s = socket.socket(); s.settimeout(3)
try:
    s.connect((sys.argv[1], int(sys.argv[2]))); print("connected")
except ConnectionRefusedError: print("refused")
except (socket.timeout, OSError): print("timeout")
' "$1" "$2"
}

r=$(probe "$INET_IP" 25)
[ "$r" = refused ] && pass "guest → internet :25 is reset" || fail "guest → internet :25: expected refused, got $r"
r=$(probe "$INET_IP" 587)
[ "$r" = connected ] && pass "guest → internet :587 connects" || fail "guest → internet :587: expected connected, got $r"
r=$(probe "$INET_IP" 443)
[ "$r" = connected ] && pass "guest → internet :443 connects" || fail "guest → internet :443: expected connected, got $r"
r=$(probe 169.254.169.254 80)
[ "$r" != connected ] && pass "guest → metadata 169.254.169.254 is fenced" || fail "guest reached 169.254.169.254"
r=$(probe 172.16.0.1 587)
[ "$r" = connected ] && pass "guest → gateway :587 connects" || fail "guest → gateway :587: expected connected, got $r"
r=$(probe 172.16.0.1 9999)
[ "$r" = timeout ] && pass "guest → gateway :9999 is dropped" || fail "guest → gateway :9999: expected timeout, got $r"
r=$(probe 172.16.0.1 587 "$INET")
[ "$r" = timeout ] && pass "off-bridge → gateway :587 is dropped" || fail "off-bridge → gateway :587: expected timeout, got $r"
# Without the weak-host DROP the off-bridge probe gets through: the rule is what stops it.
weak=(INPUT ! -i jkbr0 -d 172.16.0.1/32 -p tcp -m tcp --dport 587 -j DROP)
ip netns exec "$HOST" iptables -w -D "${weak[@]}"
r=$(probe 172.16.0.1 587 "$INET")
[ "$r" = connected ] && pass "off-bridge :587 connects without the weak-host DROP" || fail "off-bridge :587 without the DROP: expected connected, got $r"
ip netns exec "$HOST" iptables -w -I INPUT 1 "${weak[@]:1}"

# VM ↔ VM via the host. Isolation alone already stops a TCP session (the peer's reply can't cross
# back), so count what ARRIVES: a one-way UDP datagram to the peer's :80.
peer_hears() {
    ip netns exec "$PEER" python3 -c '
import socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("0.0.0.0", 80)); s.settimeout(2)
try: s.recvfrom(64); print("heard")
except socket.timeout: print("silent")
' &
    local pid=$!
    sleep 0.3
    ip netns exec "$GUEST" python3 -c '
import socket, sys
socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", (sys.argv[1], 80))
' "$PEER_IP"
    wait "$pid"
}
r=$(peer_hears)
[ "$r" = silent ] && pass "guest → peer VM via the gateway is dropped" || fail "guest → peer VM via the gateway: expected silent, got $r"
vmvm=(FORWARD -i jkbr0 -o jkbr0 -j DROP)
ip netns exec "$HOST" iptables -w -D "${vmvm[@]}"
r=$(peer_hears)
[ "$r" = heard ] && pass "guest → peer VM arrives without the DROP" || fail "guest → peer VM without the DROP: expected heard, got $r"
ip netns exec "$HOST" iptables -w -I FORWARD 1 "${vmvm[@]:1}"

# Idempotence: the script runs as ExecStartPre on every start.
before=$(ip netns exec "$HOST" iptables -S | sort)
ip netns exec "$HOST" "$SCRIPT" >/dev/null
after=$(ip netns exec "$HOST" iptables -S | sort)
[ "$before" = "$after" ] && pass "re-run adds no rules" || fail "re-run changed the ruleset: $(diff <(echo "$before") <(echo "$after") | tr '\n' ' ')"
n=$(ip netns exec "$HOST" iptables -S FORWARD | grep -c -- '--dport 25' || true)
[ "$n" = 1 ] && pass "exactly one :25 rule" || fail "expected one :25 rule, found $n"
n=$(ip netns exec "$HOST" iptables -S FORWARD | grep -c -- '-i jkbr0 -o jkbr0 -j DROP' || true)
[ "$n" = 1 ] && pass "exactly one VM ↔ VM DROP" || fail "expected one VM ↔ VM DROP, found $n"
n=$(ip netns exec "$HOST" iptables -S INPUT | grep -c -- '--dport 587 -j DROP' || true)
[ "$n" = 1 ] && pass "exactly one :587 weak-host DROP" || fail "expected one :587 DROP, found $n"
n=$(ip netns exec "$HOST" iptables -S JKRUNFW | grep -c -- '--dport 587 -j ACCEPT' || true)
[ "$n" = 1 ] && pass "exactly one :587 JKRUNFW ACCEPT" || fail "expected one :587 ACCEPT, found $n"

if [ "$FAILS" -ne 0 ]; then echo "$FAILS failure(s)"; exit 1; fi
echo "all passed"
