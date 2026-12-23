#!/usr/bin/env bash
# Build and install the backup keeper and its check VM on this machine (docs/keeper.md). Run it
# on the first install and after every update: the VM judges index layouts and tables of the
# version it was built from. tools/deploy-server.sh runs it wherever the keeper is installed.
# Needs sudo. Starts and enables nothing but the check VM's socket.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
LIB=/usr/local/lib/jkbase-keeper-check

id jkbase-keeper >/dev/null || {
    echo "no user jkbase-keeper: see docs/keeper.md, \"Install\"" >&2
    exit 1
}
if systemctl is-active --quiet jkbase-keeper.service; then
    echo "the keeper is running: try again when it is done, or stop it" >&2
    exit 1
fi

cargo build --release -p jkbase-keeper
cargo build --release -p jkbase-copycheck --target x86_64-unknown-linux-musl
OUT="${FC_DIR:-$REPO_ROOT/.firecracker}/keeper-check"
OUT="$OUT" tools/build-keeper-check.sh

sudo install -d -m 0755 -o root -g root "$LIB"
sudo install -m 0755 -o root -g root "$OUT/start" "$OUT/firecracker" "$LIB/"
sudo install -m 0644 -o root -g root "$OUT/vmlinux" "$OUT/check.ext4" "$LIB/"
sudo install -m 0755 -o root -g root target/release/jkbase-keeper /usr/local/bin/
sudo install -m 0644 -o root -g root tools/units/jkbase-keeper.{service,timer} \
    tools/units/jkbase-keeper-check.socket tools/units/jkbase-keeper-check@.service \
    /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable jkbase-keeper-check.socket
sudo systemctl restart jkbase-keeper-check.socket
echo "[keeper-check] installed; the socket is $(systemctl is-active jkbase-keeper-check.socket)"
