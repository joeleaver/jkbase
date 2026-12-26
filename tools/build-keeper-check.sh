#!/usr/bin/env bash
# Put together what the backup keeper's check VM is made of (docs/keeper.md, "The check VM"):
#   start         the static helper its unit runs
#   check.ext4    the guest: one static binary, and the e2fsck it runs on app disks
#   firecracker   the pinned release
#   vmlinux       the guest kernel
# No root, no mounts. tools/install-keeper-check.sh installs the result.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FC_DIR="${FC_DIR:-$REPO_ROOT/.firecracker}"
FC_VERSION="${FC_VERSION:-1.15.1}"
OUT="${OUT:-$FC_DIR/keeper-check}"
MUSL_BIN="${MUSL_BIN:-$REPO_ROOT/target/x86_64-unknown-linux-musl/release}"

KERNEL="$FC_DIR/vmlinux-6.12.92.bin"
[ -f "$KERNEL" ] || KERNEL="$FC_DIR/vmlinux.bin"
FC="$FC_DIR/release-v$FC_VERSION-x86_64/firecracker-v$FC_VERSION-x86_64"
GUEST="$MUSL_BIN/jkbase-copycheck"
START="$MUSL_BIN/jkbase-keeper-vm"

for f in "$KERNEL" "$FC" "$GUEST" "$START"; do
    [ -f "$f" ] || {
        echo "missing: $f" >&2
        echo "  binaries: cargo build --release -p jkbase-copycheck --target x86_64-unknown-linux-musl" >&2
        exit 1
    }
done
# Neither finds a dynamic loader where it runs.
for f in "$GUEST" "$START"; do
    file "$f" | grep -Eq 'static-pie linked|statically linked' || {
        echo "$f is not statically linked" >&2
        exit 1
    }
done

E2FSCK="$FC_DIR/keeper-e2fsck"
"$REPO_ROOT/tools/build-e2fsck.sh" "$E2FSCK" || {
    echo "the check VM's e2fsck couldn't be built; docs/keeper.md, \"The check VM\", lists what that needs" >&2
    exit 1
}

WORK="$(mktemp -d "${TMPDIR:-/tmp}/keeper-check.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/root"/{dev,proc,scratch,base,engine,root} "$WORK/out"
install -m0755 "$GUEST" "$WORK/root/init"
install -m0755 "$E2FSCK" "$WORK/root/e2fsck"
size_kib=$(($(du -sk "$WORK/root" | cut -f1) * 5 / 4 + 4096))
truncate -s "${size_kib}K" "$WORK/out/check.ext4"
mkfs.ext4 -F -q -O ^has_journal -E root_owner=0:0 -d "$WORK/root" "$WORK/out/check.ext4"
install -m0755 "$START" "$WORK/out/start"
install -m0755 "$FC" "$WORK/out/firecracker"
install -m0644 "$KERNEL" "$WORK/out/vmlinux"
chmod 0644 "$WORK/out/check.ext4"

mkdir -p "$OUT"
for f in start firecracker vmlinux check.ext4; do
    cp --sparse=always "$WORK/out/$f" "$OUT/.$f.new"
    chmod --reference="$WORK/out/$f" "$OUT/.$f.new"
    mv -f "$OUT/.$f.new" "$OUT/$f"
done
echo "[keeper-check] $OUT ($(du -sh "$OUT" | cut -f1))"
