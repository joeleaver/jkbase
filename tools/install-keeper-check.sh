#!/usr/bin/env bash
# Build and install the backup keeper and its check VM on this machine (docs/keeper.md). Run it
# on the first install and after every update: the VM judges index layouts and tables of the
# version it was built from. tools/deploy-server.sh runs it wherever the keeper is installed.
# Needs sudo. Starts and enables nothing but the check VM's socket.
#
# Never replaces anything under a run: it holds the keeper's own run lock meanwhile, and keeps
# the timer from starting one, which then comes right after. If a run is going it changes nothing
# and exits with 75.
#
# The variables below are for tools/install-keeper-check-test.sh.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
NAME="${KEEPER_NAME:-jkbase-keeper}" # its user, and what its units are called
UNITS="${KEEPER_UNITS:-$REPO_ROOT/tools/units}"
UNIT_DIR="${KEEPER_UNIT_DIR:-/etc/systemd/system}"
LIB="${KEEPER_LIB:-/usr/local/lib/jkbase-keeper-check}"
BIN="${KEEPER_BIN:-/usr/local/bin/jkbase-keeper}"
STATE="${KEEPER_STATE:-/var/lib/jkbase-keeper}"
LAYERS="${KEEPER_LAYERS:-/var/jkbase/baselayers}"
LIMITS="${KEEPER_DISK_LIMITS:-}" # --always: cap any disk, not only a spinning one
BUILT="${KEEPER_BUILT:-}"        # what to install, already built
BUSY=75

busy() {
    echo "the keeper is running: try again when it is done, or stop it" >&2
    exit "$BUSY"
}

# As root, with the run lock held.
replace() {
    # All of it beside its place first: what fails here has changed nothing.
    trap 'rm -rf "$LIB.new" "$BIN.new"' EXIT
    rm -rf "$LIB.new"
    install -d -m 0755 "$LIB.new" "$LIB.root"
    install -m 0755 "$BUILT/start" "$BUILT/firecracker" "$LIB.new/"
    install -m 0644 "$BUILT/vmlinux" "$BUILT/check.ext4" "$LIB.new/"
    install -m 0755 "$BUILT/jkbase-keeper" "$BIN.new"
    local limits known=yes
    # shellcheck disable=SC2086
    limits="$("$BIN.new" disk-limits $LIMITS "$STATE" "$LAYERS")" || {
        # Nothing was learned about the disks, so a cap that is there stays.
        limits="" known=no
        echo "WARNING: which disks the keeper's I/O must be capped on couldn't be told: a cap set" \
            "earlier stays, and without one it is NOT capped (docs/keeper.md, \"The check VM\")" >&2
    }

    # What a killed run left behind may still be going.
    if systemctl cat "$NAME-check.socket" >/dev/null 2>&1; then
        systemctl stop "$NAME-check.socket" "$NAME-check@*.service"
    fi
    rm -rf "$LIB.old"
    if [ -e "$LIB" ]; then mv -T "$LIB" "$LIB.old"; fi
    mv -T "$LIB.new" "$LIB"
    rm -rf "$LIB.old"
    mv -T "$BIN.new" "$BIN"
    install -m 0644 "$UNITS/$NAME".{service,timer} "$UNITS/$NAME-check.socket" \
        "$UNITS/$NAME-check@.service" "$UNIT_DIR/"
    local unit conf
    for unit in "$NAME.service" "$NAME-check@.service"; do
        conf="$UNIT_DIR/$unit.d/10-disk.conf"
        if [ -n "$limits" ]; then
            install -d -m 0755 "$UNIT_DIR/$unit.d"
            printf '%s\n' "$limits" >"$conf.new"
            chmod 0644 "$conf.new"
            mv -T "$conf.new" "$conf"
        elif [ "$known" = yes ]; then
            rm -f "$conf" # no disk that needs one
        fi
    done
    systemctl daemon-reload
    local runtime=()
    case "$UNIT_DIR" in /run/*) runtime=(--runtime) ;; esac
    systemctl enable "${runtime[@]}" "$NAME-check.socket"
    systemctl restart "$NAME-check.socket"
}

if [ "${1:-}" = --replace ]; then
    umask 022
    replace
    exit 0
fi

id "$NAME" >/dev/null || {
    echo "no user $NAME: see docs/keeper.md, \"Install\"" >&2
    exit 1
}
# Said before a long build. A oneshot unit is "activating" for as long as it runs. That a run
# doesn't start later is for the lock.
case "$(systemctl show -P ActiveState "$NAME.service")" in
inactive | failed) ;;
*) busy ;;
esac

# Nothing is replaced until all of it is built.
not_built() {
    echo "WARNING: building the keeper and its check VM failed (above), so NEITHER was updated." >&2
    if [ -x "$BIN" ] && [ -d "$LIB" ]; then
        echo "  Those installed before are untouched and go on working: backups are still checked. Of a copy" \
            "in a layout or of a kind newer than they are, they say \"could not tell\" and keep it." >&2
    fi
}

if [ -z "$BUILT" ]; then
    trap not_built EXIT
    cargo build --release -p jkbase-keeper
    cargo build --release -p jkbase-copycheck --target x86_64-unknown-linux-musl
    BUILT="${FC_DIR:-$REPO_ROOT/.firecracker}/keeper-check"
    OUT="$BUILT" tools/build-keeper-check.sh
    install -m 0755 target/release/jkbase-keeper "$BUILT/"
    trap - EXIT
fi

# A timer that comes due meanwhile isn't lost: it is Persistent=, so starting it runs the keeper.
if systemctl is-active --quiet "$NAME.timer"; then
    trap 'sudo systemctl start "$NAME.timer"' EXIT
    sudo systemctl stop "$NAME.timer"
fi
# The unit makes the directory on its first run; the lock in it must be the keeper's to open, so
# the keeper's user makes it.
if ! sudo test -d "$STATE"; then
    sudo install -d -m 0700 -o "$NAME" -g "$(id -gn "$NAME")" "$STATE"
fi
sudo -u "$NAME" sh -c 'umask 077 && : >>"$1/run.lock"' sh "$STATE"
rc=0
sudo env KEEPER_NAME="$NAME" KEEPER_UNITS="$UNITS" KEEPER_UNIT_DIR="$UNIT_DIR" KEEPER_LIB="$LIB" \
    KEEPER_BIN="$BIN" KEEPER_STATE="$STATE" KEEPER_LAYERS="$LAYERS" KEEPER_BUILT="$BUILT" \
    KEEPER_DISK_LIMITS="$LIMITS" \
    flock --nonblock --conflict-exit-code "$BUSY" "$STATE/run.lock" \
    "$REPO_ROOT/tools/install-keeper-check.sh" --replace || rc=$?
if [ "$rc" = "$BUSY" ]; then busy; fi
if [ "$rc" != 0 ]; then
    echo "the keeper's install stopped halfway (exit $rc): run it again" >&2
    exit "$rc"
fi
echo "[keeper-check] installed; the socket is $(systemctl is-active "$NAME-check.socket")"
