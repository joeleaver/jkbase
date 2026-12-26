#!/usr/bin/env bash
# tools/install-keeper-check.sh against real systemd: a first install, an update, and that neither
# touches anything while a keeper runs. Everything has a name and a place of this run's own, the
# keeper is a stand-in, and all of it is removed at the end. Needs systemd and sudo; no KVM.
#
#   KEEPER=target/debug/jkbase-keeper tools/install-keeper-check-test.sh
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"
KEEPER="${KEEPER:-target/debug/jkbase-keeper}"
ID="jkinst$$"
DIR="$(mktemp -d "${TMPDIR:-/var/tmp}/$ID.XXXXXX")"
chmod 0755 "$DIR"
cleanup() {
    sudo systemctl disable --runtime "$ID-check.socket" 2>/dev/null || true
    sudo systemctl stop "$ID.timer" "$ID.service" "$ID-check.socket" 2>/dev/null || true
    sudo rm -rf /run/systemd/system/"$ID".{service,timer}{,.d} \
        /run/systemd/system/"$ID"-check{.socket,@.service}{,.d} "$DIR"
    sudo systemctl daemon-reload
    sudo systemctl reset-failed "$ID*" 2>/dev/null || true
    sudo userdel "$ID" 2>/dev/null || true
}
trap cleanup EXIT
sudo useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin "$ID"

mkdir "$DIR/units" "$DIR/built"
for u in .service .timer -check.socket -check@.service; do
    sed -e "s|/usr/local/lib/jkbase-keeper-check|$DIR/lib|g" -e "s|/run/jkbase-keeper-|/run/$ID-|" \
        -e "s|=jkbase-keeper\$|=$ID|" "tools/units/jkbase-keeper$u" >"$DIR/units/$ID$u"
done
# The keeper's stand-in takes its lock and holds it until told.
sed -i -e "s|^ExecStart=.*|ExecStart=/bin/sh -c 'exec 9>>$DIR/state/run.lock \&\& flock -n 9 \&\& while [ ! -e $DIR/state/done ]; do sleep 0.1; done'|" \
    -e "s|^ReadWritePaths=.*|BindPaths=$DIR/state|" -e '/^StateDirectory/d' "$DIR/units/$ID.service"
install -m0755 "$KEEPER" "$DIR/built/jkbase-keeper"
fill() { for f in start firecracker vmlinux check.ext4; do echo "$1 $f" >"$DIR/built/$f"; done; }

run_install() {
    KEEPER_NAME="$ID" KEEPER_UNITS="$DIR/units" KEEPER_UNIT_DIR=/run/systemd/system \
        KEEPER_LIB="$DIR/lib" KEEPER_BIN="$DIR/keeper" KEEPER_STATE="$DIR/state" \
        KEEPER_LAYERS="$DIR/nothing" KEEPER_BUILT="$DIR/built" KEEPER_DISK_LIMITS="$1" \
        tools/install-keeper-check.sh
}
fail() {
    echo "FAIL $*" >&2
    exit 1
}
# until_so <what> <command...>: within 20 s.
until_so() {
    local what="$1" i
    shift
    for i in $(seq 200); do
        if "$@"; then return; fi
        sleep 0.1
    done
    fail "it never came to this ($i): $what"
}
state_is() { [ "$(systemctl show -P ActiveState "$ID.service")" = "$1" ]; }
locked() { ! sudo flock -n "$DIR/state/run.lock" true; }
installed() {
    for f in start firecracker vmlinux check.ext4; do
        [ "$(cat "$DIR/lib/$f")" = "$1 $f" ] || fail "$f isn't the $1 one"
    done
}
refused() {
    local rc=0
    run_install "" 2>"$DIR/said" || rc=$?
    [ "$rc" = 75 ] || fail "$1: exit $rc: $(cat "$DIR/said")"
    grep -q "keeper is running" "$DIR/said" || fail "$1: $(cat "$DIR/said")"
    installed "$2"
    echo "ok   $1"
}

fill first
run_install --always
installed first
systemctl is-active --quiet "$ID-check.socket" || fail "no socket"
[ "$(sudo stat -c '%U %a' "$DIR/state/run.lock")" = "$ID 600" ] || fail "a lock the keeper can't open"
[ "$(stat -c '%U %a' "$DIR/lib.root")" = "root 755" ] || fail "the root directory"
[ -z "$(ls -A "$DIR/lib.root")" ] || fail "the root directory isn't empty"
capped() {
    for u in "$ID.service" "$ID-check@x.service"; do
        systemctl show -p IOReadIOPSMax "$u" | grep -q " 120\$" || fail "$1: $u isn't capped"
    done
}
capped "a first install"
echo "ok   a first install"

# A keeper that can't say which disks need a cap.
printf '#!/bin/sh\nexit 1\n' >"$DIR/built/jkbase-keeper"
run_install --always 2>"$DIR/said"
grep -q "a cap set earlier stays" "$DIR/said" || fail "no warning: $(cat "$DIR/said")"
capped "disk-limits failed"
install -m0755 "$KEEPER" "$DIR/built/jkbase-keeper"
echo "ok   a cap outlives a failure to look at the disks"

# A build that fails, here for want of a kernel; `cargo` does nothing.
mkdir "$DIR/bin"
printf '#!/bin/sh\n' >"$DIR/bin/cargo"
chmod 0755 "$DIR/bin/cargo"
rc=0
PATH="$DIR/bin:$PATH" FC_DIR="$DIR/nothing" KEEPER_NAME="$ID" KEEPER_LIB="$DIR/lib" KEEPER_BIN="$DIR/keeper" \
    tools/install-keeper-check.sh 2>"$DIR/said" || rc=$?
[ "$rc" = 1 ] || fail "a failed build: exit $rc"
grep -q "NEITHER was updated" "$DIR/said" && grep -q "go on working" "$DIR/said" ||
    fail "a failed build: $(cat "$DIR/said")"
installed first
systemctl is-active --quiet "$ID-check.socket" || fail "a failed build: no socket"
echo "ok   a failed build leaves the old set and says so"

fill second
sudo systemctl start "$ID.timer"
sudo systemctl start --no-block "$ID.service"
until_so "a run holds the lock" locked
state_is activating || fail "a run isn't activating"
refused "a run that goes on (activating)" first
sudo touch "$DIR/state/done"
until_so "the run ends" state_is inactive
[ "$(systemctl show -P Result "$ID.service")" = success ] || fail "the stand-in keeper failed"

# A run that began after the unit was looked at, or one not started by systemd.
sudo flock "$DIR/state/run.lock" sh -c "touch '$DIR/held'; while [ ! -e '$DIR/let-go' ]; do sleep 0.1; done" &
until_so "the lock is held" [ -e "$DIR/held" ]
refused "a run that began meanwhile" first
systemctl is-active --quiet "$ID.timer" || fail "the timer stayed off after a refusal"
touch "$DIR/let-go"
wait

run_install ""
installed second
[ ! -e "$DIR/lib.old" ] && [ ! -e "$DIR/lib.new" ] || fail "left something behind"
systemctl is-active --quiet "$ID.timer" || fail "the timer stayed off"
echo "ok   an update"

# While it installs, a run doesn't start: it finds the lock taken.
sudo rm -f "$DIR/state/done"
rc=0
sudo flock "$DIR/state/run.lock" systemctl start "$ID.service" 2>/dev/null || rc=$?
[ "$rc" != 0 ] || fail "a run started during the install"
sudo systemctl reset-failed "$ID.service"
echo "ok   no run starts during an install"
