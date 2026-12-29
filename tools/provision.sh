#!/bin/bash
#
# jkbase bare metal server provisioning script
#
# Usage: ./provision.sh <ssh-target>
# Example: ./provision.sh ubuntu@54.39.17.150
#
# Idempotent — safe to re-run for updates.
# Requires: the SSH target has passwordless sudo.
#

set -euo pipefail

if [ $# -lt 1 ]; then
    echo "Usage: $0 <ssh-target>"
    echo "Example: $0 ubuntu@54.39.17.150"
    exit 1
fi

TARGET="$1"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_ROOT="$(dirname "$SCRIPT_DIR")"
FC_VERSION="1.15.1"
FC_ARCH="x86_64"

echo "=== Provisioning jkbase on $TARGET ==="

# Phase 1: System hardening and dependencies
echo ""
echo "--- Phase 1: System setup ---"
ssh "$TARGET" 'bash -s' << 'REMOTE_SETUP'
set -euo pipefail

export DEBIAN_FRONTEND=noninteractive

# OS upgrades must never restart jkbase.service. needrestart (Ubuntu's default, run by
# unattended-upgrades and by every apt upgrade) would `systemctl restart` it after a library
# update: a plain stop that hibernates VMs serially, can overrun TimeoutStopSec and be
# SIGKILLed, and skips the zero-bounce upgrade path (docs/zero-bounce-phase2-design.md).
# jkbase restarts only via tools/deploy-server.sh. Written BEFORE the upgrade below, so
# re-running this on a live box can't trigger that restart itself. (Incident 2026-12-10.)
echo "[0/7] Keeping OS upgrades from restarting jkbase..."
sudo mkdir -p /etc/needrestart/conf.d
sudo tee /etc/needrestart/conf.d/50-jkbase.conf >/dev/null << 'NEEDRESTART'
# jkbase: never restart jkbase.service after package upgrades; it restarts only via
# tools/deploy-server.sh (the zero-bounce upgrade path). Managed by tools/provision.sh.
$nrconf{override_rc}{qr(^jkbase)} = 0;
NEEDRESTART

echo "[1/7] Updating packages..."
sudo apt-get update -qq
sudo apt-get upgrade -y -qq

echo "[2/7] Installing dependencies..."
sudo apt-get install -y -qq \
    build-essential \
    musl-tools \
    pkg-config \
    libssl-dev \
    git \
    curl \
    ufw \
    fail2ban \
    jq \
    iptables \
    ebtables \
    conntrack \
    busybox-static \
    e2fsprogs \
    flex bison libelf-dev bc libncurses-dev \
    unzip file python3 \
    erofs-utils fsverity

echo "[2b/7] Installing Docker..."
if ! command -v docker &>/dev/null; then
    curl -fsSL https://get.docker.com | sudo sh
    sudo usermod -aG docker "$(whoami)"
    echo "Docker installed: $(docker --version)"
else
    echo "Docker already installed: $(docker --version)"
fi

echo "[3/7] Configuring firewall..."
sudo ufw default deny incoming
sudo ufw default allow outgoing
sudo ufw allow ssh
# Scope the proxy ports to the PUBLIC uplink only — a bare `ufw allow 443/tcp` opens 443
# on EVERY interface incl. the runtime bridge jkbr0, which (pre-JKRUNFW) let a guest reach
# the proxy/gateway directly. guest→proxy is governed by JKRUNFW (setup-bridge.sh) now, so
# the public ports only need to be open on the uplink.
PUB_IFACE=$(ip route show default | awk '{print $5; exit}')
sudo ufw delete allow 80/tcp 2>/dev/null || true
sudo ufw delete allow 443/tcp 2>/dev/null || true
if [ -n "$PUB_IFACE" ]; then
    sudo ufw allow in on "$PUB_IFACE" to any port 80 proto tcp
    sudo ufw allow in on "$PUB_IFACE" to any port 443 proto tcp
else
    sudo ufw allow 80/tcp
    sudo ufw allow 443/tcp
fi
echo "y" | sudo ufw enable || true
sudo ufw status

echo "[4/7] Hardening SSH..."
sudo sed -i 's/^#\?PermitRootLogin.*/PermitRootLogin no/' /etc/ssh/sshd_config
sudo sed -i 's/^#\?PasswordAuthentication.*/PasswordAuthentication no/' /etc/ssh/sshd_config
sudo sed -i 's/^#\?PubkeyAuthentication.*/PubkeyAuthentication yes/' /etc/ssh/sshd_config
sudo systemctl reload ssh

echo "[5/7] Setting up KVM access..."
sudo usermod -aG kvm "$(whoami)" || true
ls -la /dev/kvm

echo "[6/7] Installing Rust..."
if ! command -v rustc &>/dev/null; then
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
    source "$HOME/.cargo/env"
else
    echo "Rust already installed: $(rustc --version)"
fi
source "$HOME/.cargo/env"
rustup target add x86_64-unknown-linux-musl
rustup target add wasm32-wasip1

echo "[7/7] Configuring system limits..."
if ! grep -q "jkbase" /etc/security/limits.d/jkbase.conf 2>/dev/null; then
    echo "* soft nofile 65536" | sudo tee /etc/security/limits.d/jkbase.conf
    echo "* hard nofile 65536" | sudo tee -a /etc/security/limits.d/jkbase.conf
fi

echo "System setup complete."
REMOTE_SETUP

# Phase 2: Firecracker + the guest kernel are set up in Phase 3, AFTER the clone,
# so they reuse the maintained in-repo tooling (tools/fetch-firecracker.sh +
# tools/build-kernel.sh) — one source of truth shared with local dev (tools/dev).
# (The old inline Phase 2 downloaded a 6.1 kernel that CANNOT mount erofs, so the
# B2 layered runtime never worked from a fresh provision; the 6.12 kernel had to
# be placed by hand. Phase 3 now builds the correct 6.12 kernel.)

# Phase 3: Clone and build jkbase
echo ""
echo "--- Phase 3: Build jkbase ---"
ssh "$TARGET" 'bash -s' << 'REMOTE_BUILD'
set -euo pipefail
source "$HOME/.cargo/env"

JKBASE_DIR="$HOME/jkbase"

if [ -d "$JKBASE_DIR/.git" ]; then
    echo "Updating jkbase..."
    cd "$JKBASE_DIR"
    git pull --ff-only
else
    echo "Cloning jkbase..."
    git clone git@github.com:joeleaver/jkhost.git "$JKBASE_DIR"
    cd "$JKBASE_DIR"
fi

source tools/judge-server-build.sh
echo "Building jkbase-server..."
cargo build --release -p jkbase-server -p jkbase-cli 2>&1 | tail -3
judge_server_build

echo "Building jkbase-agent (musl)..."
cargo build --release -p jkbase-agent --target x86_64-unknown-linux-musl 2>&1 | tail -3

echo "Building jkbuild-init (musl, build-VM PID1)..."
cargo build --release -p jkbuild --bin jkbuild-init --target x86_64-unknown-linux-musl 2>&1 | tail -3

# Firecracker release — shared fetch+verify with local dev (one source of truth).
echo "Fetching Firecracker (shared tools/fetch-firecracker.sh)..."
FC_DIR="$HOME/.firecracker" tools/fetch-firecracker.sh

# Guest kernel: build the 6.12 erofs/overlay/verity kernel the B2 layered runtime
# REQUIRES (the old 6.1 download could not mount erofs). Idempotent: skips if the
# built kernel already has the must-have config symbols. ~10-15 min on first run.
KOUT="$HOME/.firecracker/vmlinux-6.12.92.bin"
KCFG="$HOME/.firecracker/kernel-build/linux-6.12.92/.config"
need_kernel=1
if [ -f "$KOUT" ] && [ -f "$KCFG" ] && \
   grep -q "^CONFIG_EROFS_FS=y" "$KCFG" && grep -q "^CONFIG_OVERLAY_FS=y" "$KCFG"; then
    need_kernel=0
fi
if [ "$need_kernel" = 1 ]; then
    echo "Building the 6.12 guest kernel (erofs/overlay/verity; ~10-15 min)..."
    OUT="$KOUT" tools/build-kernel.sh 2>&1 | tail -5
fi
# Adopt it as vmlinux.bin (the name the server + tests resolve).
ln -sfn "vmlinux-6.12.92.bin" "$HOME/.firecracker/vmlinux.bin"

echo "Build complete."
ls -lh target/release/jkbase-server target/release/jkbase \
    target/x86_64-unknown-linux-musl/release/jkbase-agent \
    target/x86_64-unknown-linux-musl/release/jkbuild-init \
    "$HOME/.firecracker/vmlinux.bin"
REMOTE_BUILD

# Phase 4: Setup systemd service and network
echo ""
echo "--- Phase 4: Service setup ---"
ssh "$TARGET" 'bash -s' << 'REMOTE_SERVICE'
set -euo pipefail

JKBASE_DIR="$HOME/jkbase"

# Create data directory
sudo mkdir -p /var/jkbase
sudo chown "$(whoami):$(whoami)" /var/jkbase

# Prebuild the runtime VM rootfs (apko Wolfi userland + chrony + the agent as
# /sbin/init) into the data dir. The server runs as root via systemd and can't
# reach the deploy user's apko, so it consumes this prebuilt artifact on first
# start. apko isn't a base-OS package; ensure-apko.sh installs just apko if missing
# (idempotent) — not install-image-tools.sh, which also fetches bun (needs `unzip`).
export PATH="$HOME/.local/bin:$PATH"
"$JKBASE_DIR/tools/ensure-apko.sh"
echo "Building runtime rootfs (apko Wolfi + chrony + agent)..."
AGENT_BIN="$JKBASE_DIR/target/x86_64-unknown-linux-musl/release/jkbase-agent" \
    OUT=/var/jkbase/base-rootfs.ext4 "$JKBASE_DIR/tools/build-runtime-rootfs.sh"

# Runtime-VM bridge provisioner (ExecStartPre, per-boot). Installs the maintained
# in-repo script (one source of truth, shared with local dev) rather than an inline
# heredoc — so deploy-server.sh can re-sync rule changes to already-provisioned boxes.
# It creates jkbr0, enables NAT'd egress to the public internet, and DROPS forwarding
# from jkbr0 to link-local/cloud-metadata (SSRF guard; all tenants untrusted).
sudo cp "$JKBASE_DIR/tools/setup-bridge.sh" /usr/local/bin/jkbase-bridge.sh
sudo chmod +x /usr/local/bin/jkbase-bridge.sh

# Build cgroup provisioner (ExecStartPre, per-boot). Build VMs run under the jailer
# in leaf cgroups beneath /sys/fs/cgroup/jkbase-build; that parent must exist with
# +cpu +memory +pids delegated or a hostile build's memory.max never applies and it
# can drive HOST OOM (threat model: all tenants untrusted). Install the maintained
# in-repo script (one source of truth, shared with local dev's `tools/dev net`).
sudo cp "$JKBASE_DIR/tools/setup-build-cgroup.sh" /usr/local/bin/jkbase-build-cgroup.sh
sudo chmod +x /usr/local/bin/jkbase-build-cgroup.sh

# Runtime cgroup provisioner (ExecStartPre, per-boot). Tenant VMs are migrated into leaf
# cgroups beneath /sys/fs/cgroup/jkbase-runtime so they survive `systemctl restart` and the
# next jkbase-server can re-adopt them (zero-bounce upgrades; docs/vm-readoption-design.md §1).
sudo cp "$JKBASE_DIR/tools/setup-runtime-cgroup.sh" /usr/local/bin/jkbase-runtime-cgroup.sh
sudo chmod +x /usr/local/bin/jkbase-runtime-cgroup.sh

# Isolated build network provisioner (ExecStartPre, reboot-surviving). Creates the
# jkbuild0 bridge + JKBUILD firewall so build VMs can reach ONLY the egress proxy
# on the build gateway (default-deny; no internet, no other VMs, no NAT). Required
# because the server runs with --build-net (fail-closed: it refuses to start if the
# bridge/rules are missing). Install the maintained script verbatim. Note: this
# deliberately does NOT touch the global net.bridge.bridge-nf-call-iptables sysctl
# — the isolation rests on INPUT-allowlist (L3 local delivery) + FORWARD DROP +
# no-NAT + per-TAP bridge port-isolation + IPv6-disabled-on-bridge, none of which
# need bridge netfilter, so we avoid a system-wide change to the runtime bridge.
sudo cp "$JKBASE_DIR/tools/setup-build-net.sh" /usr/local/bin/jkbase-build-net.sh
sudo chmod +x /usr/local/bin/jkbase-build-net.sh

# Socket-activation units (zero-bounce Phase 2). systemd owns the public :80/:443 listening sockets
# for the unit's life, so a `systemctl restart jkbase` (service-only) never closes them — new
# connections queue in the kernel backlog for the successor instead of ECONNREFUSED. NO PartOf= (it
# would cycle the socket on a service restart and re-open the gap). api/storage are deliberately NOT
# activated: they stay in-process 127.0.0.1 binds so their loopback P0 invariant stays structural.
# See docs/zero-bounce-phase2-design.md.
sudo cp "$JKBASE_DIR/tools/units/jkbase-proxy-http.socket"  /etc/systemd/system/jkbase-proxy-http.socket
sudo cp "$JKBASE_DIR/tools/units/jkbase-proxy-https.socket" /etc/systemd/system/jkbase-proxy-https.socket

# Lift the listen-backlog ceiling: the no-acceptor window during the successor's cold start
# (ExecStartPre + adopt_or_reap) queues new connections; net.core.somaxconn silently clamps the
# units' Backlog=4096, so raise it to match (adversarial MED-6).
echo 'net.core.somaxconn = 4096' | sudo tee /etc/sysctl.d/99-jkbase-somaxconn.conf > /dev/null
sudo sysctl -q -w net.core.somaxconn=4096 || true

# udev leaves jkbase's own disks alone (installs the rule and checks that it works).
sudo "$JKBASE_DIR/tools/install-loop-rules.sh" /var/jkbase

# The secrets are files only root reads, and .env names them (docs/server-secret-files.md). .env is
# root-only too: an older setup may still hold a secret itself.
sudo install -d -m 0700 -o root -g root /var/jkbase/secrets
if [ ! -f /var/jkbase/.env ]; then
    {
        echo "# jkbase environment"
        echo "# ACME_EMAIL="
        echo "#"
        echo "# Wildcard TLS via ACME DNS-01 — pick a provider (default: cloudflare):"
        echo "# ACME_DNS_PROVIDER=cloudflare"
        echo "# CLOUDFLARE_API_TOKEN_FILE=/var/jkbase/secrets/cloudflare-api-token"
        echo "# CLOUDFLARE_ZONE_ID="
        echo "#"
        echo "# …or any RFC2136 (dynamic-update) DNS server (BIND/Knot/PowerDNS/etc):"
        echo "# ACME_DNS_PROVIDER=rfc2136"
        echo "# RFC2136_NAMESERVER=ns1.example.com:53"
        echo "# RFC2136_TSIG_NAME=acme-key"
        echo "# RFC2136_TSIG_SECRET_FILE=/var/jkbase/secrets/rfc2136-tsig   # holds base64, as in a BIND key file"
        echo "# RFC2136_TSIG_ALGORITHM=hmac-sha256"
        echo "# RFC2136_ZONE=                 # defaults to --domain"
        echo "#"
        echo "# Platform-operator admin token (optional):"
        echo "# JKBASE_ADMIN_TOKEN_FILE=/var/jkbase/secrets/admin-token"
    } | sudo tee /var/jkbase/.env > /dev/null
fi
sudo chown root:root /var/jkbase/.env
sudo chmod 0600 /var/jkbase/.env

# Create systemd service with TLS.
#   --build-net           : isolated jkbuild0 bridge + JKBUILD firewall (fail-closed).
#   --build-proxy-any-port: the SECOND egress proxy on :3129 (allowlist bypassed,
#       SSRF pin retained) for `builder = "dockerfile"` builds. Safe to default-on
#       because the firewall opens :3129 to NO build VM blanket — jkbase-server grants
#       it per-source to one dockerfile VM's guest IP for the life of that build, so a
#       hostile non-dockerfile build can't reach broad egress. (Requires bun.ext4 +
#       dockerfile.ext4 toolchains + baselayers baked under /var/jkbase; see below.)
sudo tee /etc/systemd/system/jkbase.service > /dev/null << SERVICE
[Unit]
Description=jkbase platform server
After=network.target
Wants=network.target
# Zero-bounce Phase 2: inherit the socket-activated :80/:443 fds. Requires= propagates stop only
# socket->service (a service restart leaves the sockets — and their backlog — bound). NO PartOf=.
Requires=jkbase-proxy-http.socket jkbase-proxy-https.socket
After=jkbase-proxy-http.socket jkbase-proxy-https.socket

[Service]
Type=simple
User=root
EnvironmentFile=/var/jkbase/.env
# Pass the named fds even when started DIRECTLY (systemctl restart), not only on socket traffic —
# socket INHERITANCE, not lazy activation (the service stays WantedBy=multi-user.target and runs the
# metering/scheduler/build loops). take_listener("proxy-http"/"proxy-https") adopts these.
Sockets=jkbase-proxy-http.socket
Sockets=jkbase-proxy-https.socket
ExecStartPre=/usr/local/bin/jkbase-bridge.sh
ExecStartPre=/usr/local/bin/jkbase-build-cgroup.sh
# `-` prefix: the runtime cgroup is NON-essential (the server self-creates the per-id leaf via
# create_dir_all; a missing/failing script just costs upgrade-survival, never blocks startup), so
# its absence/failure must never brick the service start.
ExecStartPre=-/usr/local/bin/jkbase-runtime-cgroup.sh
ExecStartPre=/usr/local/bin/jkbase-build-net.sh
ExecStart=$JKBASE_DIR/target/release/jkbase-server \
    --data-dir /var/jkbase \
    --fc-dir $HOME/.firecracker \
    --agent-bin $JKBASE_DIR/target/x86_64-unknown-linux-musl/release/jkbase-agent \
    --api-port 9090 \
    --proxy-port 80 \
    --domain jkbase.app \
    --tls \
    --https-port 443 \
    --build-net \
    --build-proxy-any-port 3129
Restart=on-failure
RestartSec=5
LimitNOFILE=65536
# Firecracker VMs are children in this unit's cgroup. With the default
# KillMode=control-group, "systemctl restart/stop" SIGTERMs every Firecracker
# process at the same instant as jkbase-server, so the orchestrator's graceful
# hibernate races a dying VM and fails with "failed to pause VM". KillMode=mixed
# sends SIGTERM to jkbase-server ONLY; it then pauses+snapshots and kills each
# VM itself before exiting. TimeoutStopSec gives that drain time before SIGKILL.
KillMode=mixed
TimeoutStopSec=120

[Install]
WantedBy=multi-user.target
SERVICE

sudo systemctl daemon-reload
# Judges each build before it starts (docs/start-check.md).
sudo "$JKBASE_DIR/tools/install-start-check.sh"
# enable (NOT --now): on a box where an old in-process server still holds :80/:443, starting the
# socket now would fail EADDRINUSE. The service's Requires= pulls the sockets in during its OWN
# start job (after any prior stop frees the ports); thereafter they stay bound across every restart.
sudo systemctl enable jkbase-proxy-http.socket jkbase-proxy-https.socket
sudo systemctl enable jkbase

# Bake the default build-VM toolchain image if absent (busybox "passthrough", B1).
# select_toolchain reads <data-dir>/toolchains/ with precedence
# {language}.ext4 -> {kind}.ext4 -> default.ext4. Without it, any build with a
# server/function target fails "no toolchain image"; static-only sites are
# unaffected. Built with `mkfs.ext4 -d` (no mount/loop/root-fs-parse, P0-3-safe).
TOOLCHAIN=/var/jkbase/toolchains/default.ext4
if [ ! -f "$TOOLCHAIN" ]; then
    echo "Baking default build toolchain..."
    sudo BUSYBOX=/bin/busybox "$JKBASE_DIR/tools/build-toolchain.sh" "$TOOLCHAIN"
else
    echo "Build toolchain already present: $TOOLCHAIN"
fi

echo "Service installed. Start with: sudo systemctl start jkbase"
echo "Logs: sudo journalctl -u jkbase -f"
REMOTE_SERVICE

echo ""
echo "=== Provisioning complete ==="
echo ""
echo "Next steps:"
echo "  1. Set env vars in /var/jkbase/.env (ACME_EMAIL + your ACME_DNS_PROVIDER creds — see the file's comments)"
echo "  2. Start the service:  ssh $TARGET 'sudo systemctl start jkbase'"
echo "  3. Init the platform:  ssh $TARGET 'jkbase init <email> --api http://127.0.0.1:9090'  (API is loopback-only; remote CLI uses https://api.<domain> via the proxy)"
echo "  4. Point DNS:          *.jkbase.app → <server-ip>"
echo ""
