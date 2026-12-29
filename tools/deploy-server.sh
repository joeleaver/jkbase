#!/bin/bash
#
# Deploy updated jkbase to a provisioned server
#
# Usage: ./deploy-server.sh <ssh-target>
# Example: ./deploy-server.sh ubuntu@54.39.17.150
#
# Pulls latest code, rebuilds, restarts the service.
#
# NOTE: this does NOT rebake the build toolchain images (rust/node/bun/… .ext4), which
# bake jkbuild-init (the in-VM build driver). After a change to the jkbuild lifecycle or
# a toolchain input, refresh them with tools/rebake-toolchains.sh (it injects the
# build-mirror CA and verifies it landed before swapping) — otherwise the host emits new
# build behaviour the stale baked jkbuild-init ignores.
#

set -euo pipefail

if [ $# -lt 1 ]; then
    echo "Usage: $0 <ssh-target>"
    echo "Example: $0 ubuntu@54.39.17.150"
    exit 1
fi

TARGET="$1"

echo "=== Deploying jkbase to $TARGET ==="

# Keepalive: the release rebuild streams nothing for minutes (cargo output is
# piped to `tail`), so an idle SSH session can be dropped mid-deploy. Send a
# keepalive every 15s and tolerate a couple of minutes of silence.
ssh -o ServerAliveInterval=15 -o ServerAliveCountMax=8 "$TARGET" 'bash -s' << 'REMOTE'
set -euo pipefail
source "$HOME/.cargo/env"

cd "$HOME/jkbase"

echo "Pulling latest..."
git pull --ff-only

# The release compile below (and everything else this script starts) yields the disk to
# tenants: it runs in the low-weight jkbase-ops cgroup. Sourced AFTER the pull so the
# helper is the version being deployed.
source tools/join-ops-cgroup.sh

# From before the build until the API answers: the backups' switch-off mustn't restart the server in
# between (tools/restart-lock.sh).
source tools/restart-lock.sh
jkbase_restart_lock

source tools/judge-server-build.sh
echo "Building jkbase-server + CLI..."
cargo build --release -p jkbase-server -p jkbase-cli 2>&1 | tail -3

judge_server_build

echo "Building jkbase-agent (musl)..."
cargo build --release -p jkbase-agent --target x86_64-unknown-linux-musl 2>&1 | tail -3

# Rebuild the runtime rootfs (apko Wolfi userland + chrony + the new agent as
# /sbin/init) so the agent's chrony-based guest clock discipline ships with this
# deploy. The server runs as root via systemd and can't reach the deploy user's
# apko, so we build the artifact here (as the deploy user) and the server consumes
# it. apko isn't a base-OS package; ensure-apko.sh installs just apko if missing
# (idempotent). We use it rather than install-image-tools.sh, which also fetches bun
# and so needs `unzip` — absent on a minimal server box.
export PATH="$HOME/.local/bin:$PATH"
./tools/ensure-apko.sh
echo "Building runtime rootfs (apko Wolfi + chrony + agent)..."
AGENT_BIN="$HOME/jkbase/target/x86_64-unknown-linux-musl/release/jkbase-agent" \
    OUT=/var/jkbase/base-rootfs.ext4 ./tools/build-runtime-rootfs.sh

# Clean stale loop mounts from any previous failed content image builds
echo "Cleaning stale mounts..."
# The server attaches tenants' disks meanwhile, so a listed number may be one of theirs by now. Held
# open, a loop keeps its file until we close it: look again then, and only then unmount and unbind.
for dev in $(losetup -l -n -O NAME,BACK-FILE 2>/dev/null | grep /var/jkbase/content-images | awk '{print $1}'); do
    sudo bash -c '
        exec 9<"$1" || exit 0
        case "$(losetup -n -O BACK-FILE "$1")" in /var/jkbase/content-images/*) ;; *) exit 0 ;; esac
        mp=$(findmnt -rn -S "$1" -o TARGET || true)
        if [ -n "$mp" ]; then
            umount "$mp" || true
            rmdir "$mp" || true
        fi
        losetup -d "$1"
    ' _ "$dev" 2>/dev/null || true
done

# Ensure the live unit drains VMs cleanly on restart. Firecracker processes are
# children in jkbase.service's cgroup; the default KillMode=control-group SIGTERMs
# them at the same instant as jkbase-server, racing graceful hibernation ("failed
# to pause VM"). A drop-in (idempotent, no ExecStart duplication) fixes already-
# provisioned boxes that predate the provision.sh change.
echo "Refreshing systemd drain settings..."
sudo mkdir -p /etc/systemd/system/jkbase.service.d
sudo tee /etc/systemd/system/jkbase.service.d/10-drain.conf > /dev/null << 'DROPIN'
[Service]
KillMode=mixed
TimeoutStopSec=120
# Runtime-cgroup provisioner (VM re-adoption §1): an additive ExecStartPre so already-provisioned
# boxes whose main unit predates it still create /sys/fs/cgroup/jkbase-runtime before the server
# starts. Idempotent if the main unit (fresh provision) also lists it. The `-` prefix makes it
# NON-essential: the script is installed by the cp below (before this restart), but if a deploy
# aborts in the window between this daemon-reload and that cp, a later restart must not brick on a
# missing ExecStartPre — and the server self-creates the per-id leaf anyway, so a failure here only
# costs upgrade-survival, never startup.
ExecStartPre=-/usr/local/bin/jkbase-runtime-cgroup.sh
DROPIN
sudo systemctl daemon-reload

# Re-sync the ExecStartPre helpers from the repo. provision.sh installs these once;
# without this, edits to the bridge/firewall/cgroup setup never reach an already-
# provisioned box — it keeps running the old /usr/local/bin copies, so a security-
# relevant change (e.g. the per-dockerfile-VM egress scoping, or the runtime-bridge
# link-local/metadata SSRF DROP) silently wouldn't take effect. Re-copied BEFORE the
# restart so the next ExecStartPre runs the current rules. (jkbase-bridge.sh is now a
# maintained standalone script — tools/setup-bridge.sh — carrying the full prod NAT +
# FORWARD rules, so it IS safe to re-sync here, unlike the old dev-only stub.)
echo "Re-syncing ExecStartPre helper scripts..."
sudo cp "$HOME/jkbase/tools/setup-bridge.sh" /usr/local/bin/jkbase-bridge.sh
sudo cp "$HOME/jkbase/tools/setup-build-cgroup.sh" /usr/local/bin/jkbase-build-cgroup.sh
sudo cp "$HOME/jkbase/tools/setup-runtime-cgroup.sh" /usr/local/bin/jkbase-runtime-cgroup.sh
sudo cp "$HOME/jkbase/tools/setup-build-net.sh" /usr/local/bin/jkbase-build-net.sh
sudo chmod +x /usr/local/bin/jkbase-bridge.sh /usr/local/bin/jkbase-build-cgroup.sh /usr/local/bin/jkbase-runtime-cgroup.sh /usr/local/bin/jkbase-build-net.sh

# Socket-activation units (zero-bounce Phase 2): refresh the two public-listener socket units +
# install the wiring drop-in (mirrors 10-drain.conf) so an already-provisioned box gets
# Requires=/After=/Sockets= without a full provision.sh re-run. NEVER `restart` an active socket —
# that drops the listen backlog and re-opens the gap; deploys touch only the service.
echo "Refreshing socket-activation units (Phase 2)..."
sudo cp "$HOME/jkbase/tools/units/jkbase-proxy-http.socket"  /etc/systemd/system/jkbase-proxy-http.socket
sudo cp "$HOME/jkbase/tools/units/jkbase-proxy-https.socket" /etc/systemd/system/jkbase-proxy-https.socket
sudo tee /etc/systemd/system/jkbase.service.d/20-sockets.conf > /dev/null << 'DROPIN'
[Unit]
# NO PartOf= — that would cycle the sockets on a service restart and re-open the gap. Requires=
# propagates stop only socket->service, never service->socket.
Requires=jkbase-proxy-http.socket jkbase-proxy-https.socket
After=jkbase-proxy-http.socket jkbase-proxy-https.socket
[Service]
Sockets=jkbase-proxy-http.socket
Sockets=jkbase-proxy-https.socket
DROPIN
# Lift the listen-backlog ceiling so the units' Backlog=4096 isn't silently clamped during the
# successor's cold-start no-acceptor window (adversarial MED-6).
echo 'net.core.somaxconn = 4096' | sudo tee /etc/sysctl.d/99-jkbase-somaxconn.conf > /dev/null
sudo sysctl -q -w net.core.somaxconn=4096 || true
sudo systemctl daemon-reload   # does NOT drop already-bound sockets
# enable (NOT --now): on the FIRST deploy of this code the old in-process server still holds
# :80/:443, so `start`ing the socket now would EADDRINUSE and (set -e) abort the deploy mid-flight.
# The service's Requires= pulls the sockets up during the restart's start job (after the stop frees
# the ports). FIRST deploy bounces once (old binary predates the sockets); every deploy after is
# gapless. A future socket port-edit also bounces once (must restart the socket).
sudo systemctl enable jkbase-proxy-http.socket jkbase-proxy-https.socket

# Re-scope ufw 80/443 to the public uplink on already-provisioned boxes. provision.sh only
# runs once, so an existing box keeps the broad `ufw allow 80/443` on EVERY interface (incl.
# jkbr0). JKRUNFW (re-synced above, evaluated before ufw) is the load-bearing control; this
# is defense in depth so the broad rule doesn't linger. Idempotent; skips if ufw is inactive.
if command -v ufw >/dev/null 2>&1 && sudo ufw status 2>/dev/null | grep -q "Status: active"; then
    DEPLOY_PUB_IFACE=$(ip route show default | awk '{print $5; exit}')
    if [ -n "$DEPLOY_PUB_IFACE" ]; then
        sudo ufw delete allow 80/tcp 2>/dev/null || true
        sudo ufw delete allow 443/tcp 2>/dev/null || true
        sudo ufw allow in on "$DEPLOY_PUB_IFACE" to any port 80 proto tcp >/dev/null || true
        sudo ufw allow in on "$DEPLOY_PUB_IFACE" to any port 443 proto tcp >/dev/null || true
    fi
fi

# ebtables is required when --build-proxy-any-port is active (the server's L2
# source-guard, ensure_source_guard, fails closed without it). provision.sh installs
# it on fresh boxes; guarantee it here too so deploying this branch to a box
# provisioned before that line can't self-brick at startup.
if ! command -v ebtables >/dev/null 2>&1; then
    echo "Installing ebtables (build source-guard dependency)..."
    sudo apt-get install -y -qq ebtables
fi

# The fence around every runtime VM needs iproute2's `bridge`: no VM starts without it.
if ! command -v bridge >/dev/null 2>&1; then
    echo "Installing iproute2 (runtime VM fence dependency)..."
    sudo apt-get install -y -qq iproute2
fi

# Without it no address of a removed VM is ever given out again.
if ! command -v conntrack >/dev/null 2>&1; then
    echo "Installing conntrack (runtime VM slot dependency)..."
    sudo apt-get install -y -qq conntrack
fi

# udev leaves jkbase's own disks alone. Checked on the spot: a failure stops the deploy here,
# before the restart.
echo "Installing the udev rule for jkbase's disks..."
sudo "$HOME/jkbase/tools/install-loop-rules.sh" /var/jkbase

# Again: the running server may have come to need more since the build. Nothing was kept meanwhile,
# so what a refusal restores is the build that runs.
judge_server_build

# VM re-adoption §8: mark this restart as an UPGRADE so the OUTGOING server leaves its tenant
# VMs running (in the jkbase-runtime cgroup) for the incoming server to re-adopt, instead of
# draining/hibernating them. The incoming server clears the flag once adoption completes; the
# trap removes it if THIS deploy dies before/at the restart, so a crashed deploy can't leave a
# stale flag that makes a later operator `stop` skip the drain. First deploy of this code still
# bounces once (the OLD server predates the flag check); upgrades after that are zero-bounce.
# (Older than 300s ⇒ the server ignores it anyway — belt to the trap's suspenders.)
trap 'sudo rm -f /var/jkbase/.upgrading 2>/dev/null || true' EXIT
{ date +%s; echo "$$"; } | sudo tee /var/jkbase/.upgrading >/dev/null

echo "Restarting service..."
sudo systemctl restart jkbase

sleep 3
# Only shown. It fails for a unit that isn't active (a refused start, waiting for its next try), and the
# loop below is what says so, with the journal.
sudo systemctl status jkbase --no-pager | head -10 || true

echo ""
# The control API on :9090 opens only AFTER VM re-adoption finishes (~10 s per surviving
# tenant VM; 7 VMs ≈ 60-90 s on prod), so a fixed 30 s wait gave up too early and the site
# deploys below ran against a dead API. Wait scaled by progress: the deadline slides while the
# journal keeps producing new lines (re-adoption logs as it goes), bounded by an idle limit
# and a hard cap. A dead service or an expired wait aborts the deploy — never fall through.
API_IDLE_LIMIT=180   # seconds with no new journal output before giving up
API_HARD_CAP=600     # absolute ceiling, whatever the journal says
echo ""
echo "Waiting for API (idle limit ${API_IDLE_LIMIT}s, hard cap ${API_HARD_CAP}s)..."
start=$(date +%s)
last_progress=$start
# Progress = the count of journal lines since the restart changed (a last-line compare would
# miss repeated identical lines).
last_count=0
last_line=""
while :; do
    if curl -sf --max-time 3 http://127.0.0.1:9090/health > /dev/null 2>&1; then
        echo "API ready after $(( $(date +%s) - start ))s."
        break
    fi
    now=$(date +%s)
    # Also trips on a crash-restart loop ("activating (auto-restart)"): failing loudly is intended.
    if ! sudo systemctl is-active --quiet jkbase; then
        echo "ERROR: jkbase service is not active; API will not come up." >&2
        sudo journalctl -u jkbase -n 30 --no-pager >&2 || true
        exit 1
    fi
    count=$(sudo journalctl -u jkbase --since "@$start" --no-pager -o cat 2>/dev/null | wc -l || true)
    if [ "$count" != "$last_count" ]; then
        last_count=$count
        last_progress=$now
    fi
    last_line=$(sudo journalctl -u jkbase -n 1 --no-pager -o cat 2>/dev/null || true)
    if [ $(( now - last_progress )) -ge "$API_IDLE_LIMIT" ] || [ $(( now - start )) -ge "$API_HARD_CAP" ]; then
        echo "ERROR: API did not come up on :9090 after $(( now - start ))s (no log progress for $(( now - last_progress ))s)." >&2
        sudo journalctl -u jkbase -n 30 --no-pager >&2 || true
        exit 1
    fi
    echo "  ...waiting ($(( now - start ))s): ${last_line:0:120}"
    sleep 5
done
# Before the lock goes: from then on a `.upgrading` may be the switch-off's own.
sudo rm -f /var/jkbase/.upgrading
trap - EXIT
jkbase_restart_unlock

# The backup keeper's check VM knows the index layouts and tables of the version it was built from
# (docs/keeper.md). Not essential to the deploy: an old one answers "could not tell". While the
# keeper runs it is left as it is.
if [ -x /usr/local/bin/jkbase-keeper ]; then
    echo "Updating the backup keeper and its check VM..."
    (cd "$HOME/jkbase" && FC_DIR="$HOME/.firecracker" ./tools/install-keeper-check.sh) ||
        echo "WARNING: the backup keeper and its check VM were not updated (why is above); the server was. Run tools/install-keeper-check.sh by hand" >&2
fi

# Deploy www and console if credentials exist
if [ -f "$HOME/.jkbase/credentials" ]; then
    CLI="$HOME/jkbase/target/release/jkbase"

    # Ensure projects exist (ignore conflict errors)
    $CLI project create www --api http://127.0.0.1:9090 2>/dev/null || true
    $CLI project create console --api http://127.0.0.1:9090 2>/dev/null || true

    if [ -d "$HOME/jkbase/sites/www" ]; then
        echo "Deploying www..."
        cd "$HOME/jkbase/sites/www"
        $CLI deploy --api http://127.0.0.1:9090
    fi

    if [ -d "$HOME/jkbase/sites/console" ]; then
        echo "Deploying console..."
        cd "$HOME/jkbase/sites/console"
        $CLI deploy --api http://127.0.0.1:9090
    fi
else
    echo "No credentials found — skipping site deploys."
    echo "Run 'jkbase init <email> --api http://127.0.0.1:9090' first."
fi

echo ""
echo "Deploy complete."
REMOTE
