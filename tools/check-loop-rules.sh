#!/bin/bash
# Check the installed udev rule for jkbase's disks (tools/udev/59-jkbase-disks.rules): attaches a
# small empty file of its own in the data directory, and one in its data-disks directory, and
# fails if anything reads either device. Touches no other device, removes everything it made.
#
# It goes by the device's own read counter, so it needs no list of the programs that might read.
# Nothing can act on a disk's content without reading it first, so the file's content is
# irrelevant too. A control file elsewhere must be read, and the counter must see a read made here.
#
#   sudo tools/check-loop-rules.sh [data-dir]        (default /var/jkbase)
set -euo pipefail

DATA_DIR="$(realpath -e "${1:-/var/jkbase}")"
DISKS_DIR="$(realpath -m "$DATA_DIR/data-disks")"
files=() devs=()
dev=""

cleanup() {
    for d in "${devs[@]}"; do losetup -d "$d" || true; done
    rm -f "${files[@]}"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fail() { echo "ERROR: loop device rule check: $*" >&2; exit 1; }

# Waits for udev's queue, then a moment more for daemons that react to the finished event.
settle() {
    udevadm settle --timeout=60 || fail "udev did not settle within 60s"
    sleep 2
}

reads() { awk '{print $1}' "/sys/block/${1#/dev/}/stat"; }

# Attaches a new file in directory $1 as $dev. The counter outlives a detach, so $before gets the
# value it had for that loop number beforehand (0 for a new number).
declare -A before
attach() {
    local file s
    file="$(mktemp "$1/.loop-rules-check.XXXXXX")"
    files+=("$file")
    truncate -s 8M "$file"
    udevadm settle --timeout=60 || fail "udev did not settle within 60s"
    before=()
    for s in /sys/block/loop*; do
        [ ! -e "$s/stat" ] || before["/dev/${s##*/}"]="$(reads "/dev/${s##*/}")"
    done
    dev="$(losetup --find --show "$file")"
    devs+=("$dev")
}

new_reads() { echo $(($(reads "$dev") - ${before["$dev"]:-0})); }

expect_unread() {
    settle
    local n
    n="$(new_reads)"
    [ "$n" = 0 ] || fail "$dev (a file in $1) was read $n times after $2"
}

check_dir() {
    attach "$1"
    expect_unread "$1" "attach"

    : <> "$dev"
    expect_unread "$1" "a writer closed it"

    # Both kinds: rules treat them differently, and "add" is what a boot replays.
    local action
    for action in change add; do
        timeout 60 udevadm trigger --action="$action" --settle "$dev" \
            || fail "udev did not finish a '$action' event for $dev within 60s (or refused it)"
        expect_unread "$1" "event '$action'"
    done

    dd if="$dev" of=/dev/null bs=4096 count=1 iflag=direct status=none
    [ "$(new_reads)" -gt 0 ] || fail "the read counter of $dev doesn't count"
}

case "$(realpath /var/tmp)/" in
    "$DATA_DIR"/* | "$DISKS_DIR"/*) fail "/var/tmp is inside $DATA_DIR or $DISKS_DIR" ;;
esac
attach /var/tmp
settle
[ "$(new_reads)" -gt 0 ] || fail "control $dev (a file in /var/tmp) was not read"

check_dir "$DATA_DIR"
# Absent until the server's first start.
[ ! -d "$DISKS_DIR" ] || check_dir "$DISKS_DIR"

echo "OK: nothing reads loop devices backed by files in $DATA_DIR or $DISKS_DIR; others are probed"
