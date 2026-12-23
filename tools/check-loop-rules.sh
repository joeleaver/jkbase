#!/bin/bash
# Check the installed udev rule for jkbase's disks (tools/udev/59-jkbase-disks.rules): attaches a
# small ext4 file it makes in the data directory and expects udev to record no filesystem
# metadata for it, and a control file outside it, which must be probed as usual (so the check can
# fail). Touches no other device and removes everything it made.
#
#   sudo tools/check-loop-rules.sh [data-dir]        (default /var/jkbase)
set -euo pipefail

DATA_DIR="$(realpath -e "${1:-/var/jkbase}")"
ours="" control="" ours_dev="" control_dev=""

cleanup() {
    [ -z "$ours_dev" ] || losetup -d "$ours_dev" || true
    [ -z "$control_dev" ] || losetup -d "$control_dev" || true
    rm -f "$ours" "$control"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fail() { echo "ERROR: loop device rule check: $*" >&2; exit 1; }

# The metadata udev has on record for a device, once its queue is empty.
recorded() {
    udevadm settle --timeout=60 || fail "udev did not settle"
    local props
    props="$(udevadm info --query=property --name="$1")" || fail "udev has no record of $1"
    grep -E '^ID_(FS|PART)_' <<< "$props" || true
}

ours="$(mktemp "$DATA_DIR/.loop-rules-check.XXXXXX")"
control="$(mktemp /var/tmp/loop-rules-check.XXXXXX)"
case "$(realpath "$control")" in "$DATA_DIR"/*) fail "$control is inside $DATA_DIR" ;; esac
for f in "$ours" "$control"; do
    truncate -s 8M "$f"
    mkfs.ext4 -q -F "$f"
done

ours_dev="$(losetup --find --show "$ours")"
control_dev="$(losetup --find --show "$control")"

[ -n "$(recorded "$control_dev")" ] || fail "control $control_dev ($control) was not probed"
got="$(recorded "$ours_dev")"
[ -z "$got" ] || fail "$ours_dev ($ours) was probed on attach: $got"

# Again for a later event on the attached device.
udevadm trigger --action=change --settle "$ours_dev"
got="$(recorded "$ours_dev")"
[ -z "$got" ] || fail "$ours_dev ($ours) was probed on change: $got"

echo "OK: udev skips loop devices backed by files in $DATA_DIR, and probes others"
