#!/usr/bin/env bash
# Run a mail layer's program with its own settings under the agent's own first boot (the process
# test of docs/managed-mailboxes-design.md §12). No VM, no container and no root: a network
# namespace holds the addresses of the VMs' bridge, and has no way out.
#
#   tools/stalwart/process-test.sh <layer-dir> [test]
#
# <layer-dir> is the layer's opt/stalwart, as stage.sh leaves it. Without [test], all of them.
set -euo pipefail
cd "$(dirname "$0")/../.."
LAYER="$(realpath "${1:?usage: process-test.sh <layer-dir> [test]}")"
for f in bin/stalwart etc/config.json etc/spam-rules.json.gz settings.json build.json; do
    [ -f "$LAYER/$f" ] || { echo "process-test: $LAYER has no $f" >&2; exit 1; }
done
# Built outside the namespace, where cargo may fetch; found by asking cargo where it is.
TEST="$(cargo test -p jkbase-agent --no-run --message-format json |
    python3 -c 'import json, sys
bins = [m["executable"] for m in map(json.loads, sys.stdin)
        if m.get("reason") == "compiler-artifact" and m.get("executable")
        and m["target"]["name"] == "jkbase-agent" and m["profile"]["test"]]
print(bins[-1])')"
export STALWART_LAYER="$LAYER"
exec unshare --user --map-root-user --net sh -euc '
    ip link set lo up
    for n in 1 2 3; do ip addr add 172.16.0.$n/32 dev lo; done
    exec "$1" --ignored --nocapture --test-threads=1 "mailbox::process_test::$2"
' sh "$TEST" "${2:-}"
