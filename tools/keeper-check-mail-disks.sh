#!/usr/bin/env bash
# The mail VMs' disks that vm_onbox_mail.rs has judged, for tools/keeper-check-onbox.sh: made-up mail
# stored by the mail server itself, on ext4. Needs root for loop mounts and the files' owners.
#
#   tools/keeper-check-mail-disks.sh <stalwart> <config.json> <dir>              for the cases
#   tools/keeper-check-mail-disks.sh <stalwart> <config.json> <dir> <letters>    `big`, and its server's cost
#
# <dir> gets
#   good       a mailbox whose server was killed; `body` and `table` name one file of each kind in it
#   photos     contacts and events too large for the server to list a page of, and large notices
#   new        a store with nobody in it yet
#   full       `good` with no room for anything more
#   cut-*      the disk of a server that stores letters, as a power cut would leave it: copied while
#              the device is suspended, without freezing the file system, as the copies are
set -euo pipefail
cd "$(dirname "$0")/.."
PROGRAM="$1" CONFIG="$2" OUT="$3" LETTERS="${4:-}"
CUTS="${CUTS:-8}"
OWNER="$(stat -c %u:%g "$OUT")"
DM="jkmail$$" LOOP='' LOADER=''
W="$(mktemp -d "$OUT/work.XXXXXX")"
# The server and its whole PID namespace go with it.
stop_loader() {
    [ -n "$LOADER" ] || return 0
    kill -KILL "$LOADER" 2>/dev/null || true
    wait "$LOADER" 2>/dev/null || true
    LOADER=''
}
cleanup() {
    stop_loader
    dmsetup resume "$DM" 2>/dev/null || true
    if mountpoint -q "$W/mnt"; then umount "$W/mnt" || umount -l "$W/mnt"; fi
    ! dmsetup info "$DM" >/dev/null 2>&1 || dmsetup remove --retry "$DM"
    [ -z "$LOOP" ] || losetup -d "$LOOP"
    rm -rf "$W"
}
trap cleanup EXIT
mkdir "$W/mnt"

# image <tree> <name> <size>
image() {
    truncate -s "$3" "$OUT/$2"
    mkfs.ext4 -F -q -d "$1" "$OUT/$2"
}

if [ -n "$LETTERS" ]; then
    tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/big" "$LETTERS"
    echo "big: $(du -sm "$W/big" | cut -f1) MiB, its store $(du -sm "$W/big/volumes/mailbox/db" | cut -f1) MiB"
    image "$W/big" big 8G
    COST=1 tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/big"
    chown "$OWNER" "$OUT/big"
    exit
fi

tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/good" 60
image "$W/good" good 256M
(
    cd "$W/good"
    find volumes/mailbox/blobs -type f -size -9k | sort | sed -n 1p >"$OUT/body"
    find volumes/mailbox/db/sst -name '*.sst' | sort | sed -n 1p >"$OUT/table"
)
[ -s "$OUT/body" ] && [ -s "$OUT/table" ] || {
    echo "the store has no body in a file, or no table:" >&2
    find "$W/good/volumes/mailbox" -printf '%P %s\n' | head -40 >&2
    exit 1
}
COST=1 tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/good"
PHOTOS=150 tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/photos" 3
image "$W/photos" photos 512M
tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/new" 0
image "$W/new" new 64M

cp --sparse=always "$OUT/good" "$OUT/full"
mount -o loop "$OUT/full" "$W/mnt"
dd if=/dev/zero of="$W/mnt/filler" bs=64k status=none 2>/dev/null || true
# (The kernel keeps some blocks for itself that count as free, so not %f.)
[ "$(stat -f -c %a "$W/mnt")" = 0 ] || {
    echo "the disk isn't full" >&2
    exit 1
}
umount "$W/mnt"

cp --sparse=always "$OUT/good" "$W/live"
truncate -s 4G "$W/live"
e2fsck -f -p "$W/live" >/dev/null || [ $? = 1 ]
resize2fs "$W/live" 2>/dev/null >&2
LOOP="$(losetup -f --show "$W/live")"
dmsetup create "$DM" --table "0 $(blockdev --getsz "$LOOP") linear $LOOP 0"
mount "/dev/mapper/$DM" "$W/mnt"
LOAD=1 tools/keeper-check-mailbox.py "$PROGRAM" "$CONFIG" "$W/mnt" >"$W/load.log" 2>&1 &
LOADER=$!
sleep 5
for i in $(seq "$CUTS"); do
    sleep "$((RANDOM % 3)).$((RANDOM % 10))$((RANDOM % 10))"
    kill -0 "$LOADER" 2>/dev/null || {
        echo "nothing stores letters any more:" >&2
        tail -5 "$W/load.log" >&2
        exit 1
    }
    dmsetup suspend --nolockfs "$DM"
    cp --sparse=always "$W/live" "$OUT/cut-$i"
    dmsetup resume "$DM"
done
stop_loader
chown "$OWNER" "$OUT"/{good,photos,new,full,cut-*,body,table}
