#!/usr/bin/env bash
# Load test for the static edge's read limits (card 1d): one tenant floods the edge with
# distinct large files from a slow disk while another tenant's visitor fetches small cold files.
# Runs crates/jkbase-proxy/examples/edge_flood.rs with the limits on and off.
#
# The slow disk: an ext4 image on a direct-I/O loop device, read by a cgroup whose io.max caps
# the device at --iops / --mibps (default 150 IOPS, 150 MiB/s: about one hard disk). Every read
# the proxy makes shares that cap, as every read on prod shares its hard disks. Needs sudo.
#
#   tools/edge-flood.sh [--iops N] [--mibps N] [--image PATH] [-- extra example flags]
set -euo pipefail

iops=150 mibps=150 image="${TMPDIR:-/tmp}/edge-flood.img"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --iops) iops=$2; shift 2 ;;
    --mibps) mibps=$2; shift 2 ;;
    --image) image=$2; shift 2 ;;
    --) shift; break ;;
    *) echo "unknown flag $1" >&2; exit 2 ;;
  esac
done

repo=$(cd "$(dirname "$0")/.." && pwd)
mnt=$(mktemp -d)
cg=/sys/fs/cgroup/edge-flood-$$
loop=""
cleanup() {
  sudo umount "$mnt" 2>/dev/null || true
  [[ -n $loop ]] && sudo losetup -d "$loop" 2>/dev/null || true
  rmdir "$mnt" 2>/dev/null || true
  [[ -d $cg ]] && sudo rmdir "$cg" 2>/dev/null || true
  rm -f "$image"
}
trap cleanup EXIT

cargo build -q --release -p jkbase-proxy --example edge_flood --manifest-path "$repo/Cargo.toml"
bin="$repo/target/release/examples/edge_flood"

truncate -s 12G "$image"
mkfs.ext4 -q -F "$image"
loop=$(sudo losetup --direct-io=on -f --show "$image")
sudo mount "$loop" "$mnt"
sudo chown "$(id -u):$(id -g)" "$mnt"
"$bin" prepare --dir "$mnt" "$@"
sync

majmin=$(lsblk -dno MAJ:MIN "$loop" | tr -d ' ')
sudo mkdir "$cg"
echo "$majmin riops=$iops rbps=$((mibps * 1024 * 1024))" | sudo tee "$cg/io.max" >/dev/null

for limits in off on; do
  echo "== limits $limits (disk: $iops IOPS, $mibps MiB/s)"
  sync; echo 3 | sudo tee /proc/sys/vm/drop_caches >/dev/null
  # Join the capped cgroup, then become the example (same PID, so it stays in the cgroup).
  bash -c "echo \$\$ | sudo tee $cg/cgroup.procs >/dev/null; exec $bin run --dir $mnt --limits $limits $*"
done
