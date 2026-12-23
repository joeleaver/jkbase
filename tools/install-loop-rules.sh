#!/bin/bash
# Install tools/udev/59-jkbase-disks.rules for a data directory, reload udev, and check that the
# rule works (tools/check-loop-rules.sh). Fails if the check fails. Idempotent.
#
# Disks already attached need nothing: the rule applies from their next event on.
#
#   sudo tools/install-loop-rules.sh [data-dir]      (default /var/jkbase)
#   RULES_DIR=/run/udev/rules.d                      install until the next reboot only
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
RULES_DIR="${RULES_DIR:-/etc/udev/rules.d}"
# Resolved: the kernel reports backing files by their real path.
DATA_DIR="$(realpath -e "${1:-/var/jkbase}")"

# The path goes into a udev glob, so only characters that mean themselves there.
if [[ ! "$DATA_DIR" =~ ^(/[A-Za-z0-9._-]+)+$ ]]; then
    echo "ERROR: data directory '$DATA_DIR' can't be used in a udev rule" >&2
    exit 1
fi

mkdir -p "$RULES_DIR"
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
sed "s|@DATA_DIR@|$DATA_DIR|g" "$HERE/udev/59-jkbase-disks.rules" > "$tmp"
install -m 0644 "$tmp" "$RULES_DIR/59-jkbase-disks.rules"
udevadm control --reload

"$HERE/check-loop-rules.sh" "$DATA_DIR"
