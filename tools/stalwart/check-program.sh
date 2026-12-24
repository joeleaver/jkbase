#!/usr/bin/env bash
# Refuse a mail server that may not go into the layer: one with Stalwart's enterprise features,
# which we have no licence for, or one that needs libraries the VM lacks.
#
#   tools/stalwart/check-program.sh <program>
set -euo pipefail
BIN="${1:?usage: check-program.sh <program>}"

# Only enterprise code speaks to the licence server. The second text is in every build: without it
# this check would no longer be reading the program's texts, and prove nothing.
strings="$(mktemp)"
trap 'rm -f "$strings"' EXIT
grep -aoE '[a-z]+\.stalw\.art|at your service' "$BIN" | sort -u >"$strings" || true
grep -qx 'at your service' "$strings" || { echo "check-program: can't read $BIN's texts" >&2; exit 1; }
if grep -qx 'license\.stalw\.art' "$strings"; then
    echo "check-program: $BIN has enterprise features" >&2
    exit 1
fi
if readelf -lW "$BIN" | grep -q INTERP; then
    echo "check-program: $BIN isn't static" >&2
    exit 1
fi
