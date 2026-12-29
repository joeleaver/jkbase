#!/usr/bin/env bash
# Mail backups from end to end in real microVMs (crates/jkbase-server/src/mail_vm/onbox/rehearsal.rs): copy,
# check, loss, restore, sign-in; a ruined disk replaced under its VM. On a test machine only: needs KVM, systemd, sudo and, in $P:
#   vmlinux.bin, release-v1.15.1-x86_64/, baselayers/ (the base layer), stalwart/ (docs/mail-layer.md, "Bake")
set -euo pipefail
cd "$(dirname "$0")/.."
P="${P:?the directory with the files}"
export PATH="/usr/sbin:/sbin:$PATH" CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}"
FC="$P/release-v1.15.1-x86_64"
# The mail VM's kernel, and the check VM's: the one build-keeper-check.sh takes.
kernels=("$P/vmlinux.bin")
[ ! -f "$P/vmlinux-6.12.92.bin" ] || kernels+=("$P/vmlinux-6.12.92.bin")
missing=()
for f in "${kernels[@]}" "$FC/firecracker-v1.15.1-x86_64" "$FC/jailer-v1.15.1-x86_64" \
    "$P/baselayers/platform.json" "$P/stalwart/stalwart" "$P/stalwart/build.json"; do
    [ -s "$f" ] || missing+=("$f")
done
for t in curl debugfs mkfs.erofs veritysetup iptables ebtables dmsetup losetup python3; do
    command -v "$t" >/dev/null || missing+=("the program $t")
done
[ -e /dev/kvm ] || missing+=(/dev/kvm)
[ "${#missing[@]}" = 0 ] || { printf 'missing or empty: %s\n' "${missing[@]}" >&2; exit 1; }

musl=x86_64-unknown-linux-musl
cargo build --release --target $musl -p jkbase-agent -p jkbase-copycheck
T="$(cargo metadata --format-version 1 --no-deps | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"
OUT="$P/rootfs.ext4" AGENT_BIN="$T/$musl/release/jkbase-agent" tools/build-runtime-rootfs.sh
grep -q '"stalwart"' "$P/baselayers/platform.json" ||
    ONLY=stalwart STORE="$P/baselayers" STALWART_BUILD="$P/stalwart" WORK="$P/bake" tools/build-base-layer.sh
# The programs as they are, but for the certificates they believe: also those in SSL_CERT_FILE.
as=(-p jkbase-s3 -p jkbase-server -p jkbase-keeper --features reqwest/rustls-tls-native-roots)
cargo build "${as[@]}" --bins
cargo build -p jkbase-cli
BIN="$(cargo test "${as[@]}" --bin jkbase-server --no-run --message-format json | python3 -c 'import json,sys
for m in map(json.loads, sys.stdin):
    if m.get("executable") and m["target"]["name"] == "jkbase-server" and m["profile"]["test"]: print(m["executable"])')"
[ -s "$BIN" ] || { echo "no test program" >&2; exit 1; }

U="jkreh$$"
D="$(mktemp -d "/var/tmp/$U.XXXXXX")"
trap 'sudo systemctl stop "$U.socket" "$U@*" 2>/dev/null || true
    sudo rm -f "/run/systemd/system/$U.socket" "/run/systemd/system/$U@.service"; sudo systemctl daemon-reload; sudo rm -rf "$D"' EXIT
FC_DIR="$P" MUSL_BIN="$T/$musl/release" OUT="$D/lib" tools/build-keeper-check.sh
sudo install -d -m 0755 "$D/lib.root"
sed -e "s|/run/jkbase-keeper-check.sock|$D/check.sock|" -e "s|=jkbase-keeper\$|=$(id -un)|" \
    tools/units/jkbase-keeper-check.socket | sudo tee "/run/systemd/system/$U.socket" >/dev/null
sed -e "s|/usr/local/lib/jkbase-keeper-check|$D/lib|" -e "s|/var/jkbase/baselayers|$P/baselayers|" \
    tools/units/jkbase-keeper-check@.service | sudo tee "/run/systemd/system/$U@.service" >/dev/null
chmod 0711 "$D"
sudo systemctl daemon-reload
sudo systemctl start "$U.socket"
pass=(tools/onbox-ns.sh env JKB_DATA="$D/data" JKB_FC="$FC/firecracker-v1.15.1-x86_64" JKB_KERNEL="$P/vmlinux.bin"
    JKB_ROOTFS="$P/rootfs.ext4" JKB_BASELAYERS="$P/baselayers" JKB_BIN="$T/debug" JKB_CHECK_SOCKET="$D/check.sock"
    JKB_KEEPER_UID="$(id -u)")
test=("$BIN" --ignored --exact --nocapture mail_vm::onbox::rehearsal::mail_comes_back_from_its_nightly_copy)
# The world takes a free machine only: no VMs, and no other on-box pass between two of its own.
taken() {
    pgrep firecracker >/dev/null || [ -e /run/netns/jkonbox ] || [ -e /sys/fs/cgroup/jkbase-mail ]
}
for _ in $(seq 720); do
    taken || break
    sleep 5
done
if ! sudo "${pass[@]}" "${test[@]}"; then
    # What it left if it was killed.
    sudo "${pass[@]}" JKB_ONBOX_CLEAN=1 "${test[@]}" >/dev/null || true
    exit 1
fi
