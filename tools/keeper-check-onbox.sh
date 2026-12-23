#!/usr/bin/env bash
# The backup keeper's check, in real microVMs under the real units (docs/keeper.md, "The check
# VM"): a good and several damaged copies of every kind, an engine too old, and guests that hang,
# flood, lie or leave. Made-up data only. Needs KVM, systemd, sudo, `gcc -static`, and what
# tools/dev provides (Firecracker, kernel, baselayers, the engine binary).
#
#   tools/keeper-check-onbox.sh             the cases
#   tools/keeper-check-onbox.sh --measure   what a large index and database cost
#
# Units go to /run/systemd/system under a name of this run's own, files to a directory of its
# own; both are removed at the end. Touches no installed keeper.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
FC_DIR="${FC_DIR:-$REPO_ROOT/.firecracker}"
LAYERS="${LAYERS:-$FC_DIR/baselayers}"
ENGINE="${ENGINE:-$FC_DIR/assets/rhypedb-server}"
# Layers with an engine that can't read what $ENGINE writes.
OLD_LAYERS="${OLD_LAYERS:-$FC_DIR/baselayers-prev-19cb1645}"
CARGO="${CARGO:-cargo}"
TEST=copies_are_judged_in_a_real_vm
[ "${1:-}" = --measure ] && TEST=what_a_large_copy_costs

ID="jkchk$$"
DIR="$(mktemp -d "${TMPDIR:-/var/tmp}/$ID.XXXXXX")"
LIVE="$(mktemp -d "/dev/shm/$ID.XXXXXX")"
SINCE="$(date '+%Y-%m-%d %H:%M:%S')"
cleanup() {
    sudo systemctl stop "$ID-*.socket" "$ID-*.service" 2>/dev/null || true
    sudo rm -f /run/systemd/system/"$ID"-*
    sudo systemctl daemon-reload
    rm -rf "$DIR" "$LIVE"
}
trap cleanup EXIT

$CARGO build --release -p jkbase-copycheck --target x86_64-unknown-linux-musl
MUSL_BIN="${MUSL_BIN:-$($CARGO metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; m=json.load(sys.stdin); print(m.get("build_directory") or m["target_directory"])')/x86_64-unknown-linux-musl/release}"
[ -x "$MUSL_BIN/jkbase-copycheck" ] || MUSL_BIN="$REPO_ROOT/target/x86_64-unknown-linux-musl/release"
FC_DIR="$FC_DIR" MUSL_BIN="$MUSL_BIN" OUT="$DIR/real.lib" tools/build-keeper-check.sh

# unit <name> <lib dir> <layers dir>: the installed units, but for paths, names and the user.
unit() {
    local u="$ID-$1"
    sed -e "s|/run/jkbase-keeper-check.sock|$DIR/$1.sock|" \
        -e "s|=jkbase-keeper\$|=$(id -un)|" \
        tools/units/jkbase-keeper-check.socket | sudo tee "/run/systemd/system/$u.socket" >/dev/null
    sed -e "s|/usr/local/lib/jkbase-keeper-check|$2|" -e "s|/var/jkbase/baselayers|$3|" \
        tools/units/jkbase-keeper-check@.service |
        sudo tee "/run/systemd/system/$u@.service" >/dev/null
}
unit real "$DIR/real.lib" "$LAYERS"
unit old-engine "$DIR/real.lib" "$OLD_LAYERS"
unit no-engine "$DIR/real.lib" "$DIR/nothing"
units=(real old-engine no-engine)
for mode in hang flood early rubbish lie; do
    mkdir -p "$DIR/$mode.root/dev" "$DIR/$mode.lib"
    gcc -static -O1 -D"${mode^^}" -o "$DIR/$mode.root/init" tools/keeper-check-guests.c
    cp -l "$DIR/real.lib/"{start,firecracker,vmlinux} "$DIR/$mode.lib/"
    truncate -s 8M "$DIR/$mode.lib/check.ext4"
    mkfs.ext4 -F -q -O ^has_journal -d "$DIR/$mode.root" "$DIR/$mode.lib/check.ext4"
    unit "$mode" "$DIR/$mode.lib" "$LAYERS"
    units+=("$mode")
done
chmod 0711 "$DIR"
sudo systemctl daemon-reload
for u in "${units[@]}"; do sudo systemctl start "$ID-$u.socket"; done

rc=0
KEEPER_ONBOX="$DIR" KEEPER_ONBOX_LIVE="$LIVE" KEEPER_ONBOX_ENGINE="$ENGINE" \
    $CARGO test -p jkbase-keeper --lib "$TEST" -- \
    --ignored --nocapture || rc=$?
echo "What the units used:"
sudo journalctl -q --no-pager -o cat --since "$SINCE" -u "$ID-real@*" 2>/dev/null |
    grep -i consumed | tail -5 || true
if [ "$rc" != 0 ]; then
    journalctl -q --no-pager -o cat --since "$SINCE" -u "$ID-*" 2>/dev/null | tail -40 || true
fi
exit "$rc"
