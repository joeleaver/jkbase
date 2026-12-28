#!/usr/bin/env bash
# The backup keeper's check, in real microVMs under the real units (docs/keeper.md, "The check
# VM"): a good and several damaged copies of every kind, an engine too old, and guests that hang,
# flood, lie or leave. Also what can be seen from inside the unit, and that its disk cap and its
# place in line for the kernel's out-of-memory killer hold. Made-up data only. Needs KVM, systemd, sudo, `gcc -static`,
# e2fsprogs 1.47 or later, and what
# tools/dev provides (Firecracker, kernel, baselayers, the engine binary).
#
#   tools/keeper-check-onbox.sh             the cases
#   tools/keeper-check-onbox.sh --mail      those of mail VMs' disks alone
#   tools/keeper-check-onbox.sh --measure   what a large index and database cost
#   tools/keeper-check-onbox.sh --measure-mail   what a large mailbox costs
#
# KEEPER_ONBOX_MEM (MiB for the VM), _OBJECTS, _POSTS and _LETTERS (how large) change what is measured.
# The mail server ($STALWART) is to be the one in $LAYERS.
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
PROFILE=()
KEEPER_MEM=2G
if [ "${1:-}" = --measure ]; then
    TEST=what_a_large_copy_costs
    # Making a large copy is the slow part, and is no part of the keeper: a fast build, more room.
    PROFILE=(--release)
    KEEPER_MEM=8G
fi
case "${1:-}" in
    --mail) TEST=mail_copies_are_judged_in_a_real_vm ;;
    --measure-mail) TEST=what_a_large_mailbox_costs ;;
esac
STALWART="${STALWART:-$FC_DIR/assets/stalwart/stalwart}"

# All there must be before anything is built or started, links followed.
missing=()
need() { [ -s "$1" ] || missing+=("$1"); }
# As tools/build-keeper-check.sh finds them.
FC_VERSION="${FC_VERSION:-$(sed -n 's/^FC_VERSION=.*:-\([0-9.]*\)}.*/\1/p' tools/build-keeper-check.sh)}"
need "$FC_DIR/release-v$FC_VERSION-x86_64/firecracker-v$FC_VERSION-x86_64"
KERNEL="$FC_DIR/vmlinux-6.12.92.bin"
[ -f "$KERNEL" ] || KERNEL="$FC_DIR/vmlinux.bin"
need "$KERNEL"
# layers <dir> <runtime>...: a list of layers, and the base and those runtimes' in it.
layers() {
    local dir="$1" f
    shift
    need "$dir/platform.json"
    [ -s "$dir/platform.json" ] || return 0
    while read -r f; do need "$dir/$f"; done < <(python3 -c 'import json, sys
v = json.load(open(sys.argv[1]))
for l in [v["base"]] + [v["runtimes"].get(r) or {"file": f"a layer of {r}"} for r in sys.argv[2:]]: print(l["file"])' "$dir/platform.json" "$@")
}
case "$TEST" in
    copies_are_judged_in_a_real_vm)
        layers "$LAYERS" rhypedb stalwart
        layers "$OLD_LAYERS" rhypedb
        need "$ENGINE"
        need "$STALWART"
        ;;
    what_a_large_copy_costs) layers "$LAYERS" rhypedb && need "$ENGINE" ;;
    *) layers "$LAYERS" stalwart && need "$ENGINE" && need "$STALWART" ;;
esac
need /etc/ssl/certs/ca-certificates.crt
need images/stalwart/config.json
for t in "$CARGO" gcc python3 sudo mkfs.ext4 e2fsck debugfs dumpe2fs resize2fs dmsetup losetup fsfreeze unshare ip; do
    command -v "$t" >/dev/null || missing+=("the program $t")
done
[ -w /dev/kvm ] || missing+=(/dev/kvm)
if [ "${#missing[@]}" -gt 0 ]; then
    printf 'missing or empty: %s\n' "${missing[@]}" >&2
    exit 1
fi

ID="jkchk$$"
DIR="$(mktemp -d "${TMPDIR:-/var/tmp}/$ID.XXXXXX")"
LIVE="$(mktemp -d "/dev/shm/$ID.XXXXXX")"
SINCE="$(date '+%Y-%m-%d %H:%M:%S')"
cleanup() {
    sudo systemctl stop "$ID-*.socket" "$ID-*.service" 2>/dev/null || true
    sudo rm -rf /run/systemd/system/"$ID"-*
    sudo systemctl daemon-reload
    if mountpoint -q "$DIR/mnt"; then
        sudo fsfreeze -u "$DIR/mnt" 2>/dev/null || true
        sudo umount "$DIR/mnt" || sudo umount -l "$DIR/mnt"
    fi
    # systemd made the places to mount on, as root.
    sudo rm -rf "$DIR" "$LIVE"
}
trap cleanup EXIT

# Two disks as only a kernel leaves them, for vm_onbox_disks.rs: `grown` while mounted, by the call
# the agent's grow_data_fs makes, and `orphan`, copied while a deleted file is open, which its
# orphan file then lists. The host's kernel mounts them, as they are made here.
mounted_disks() {
    local d="$DIR/disks" mnt="$DIR/mnt" own
    own="root_owner=$(id -u):$(id -g)"
    mkdir "$d" "$mnt"
    truncate -s 512M "$d/grown" "$d/live"
    mkfs.ext4 -F -q -b 4096 -E "$own" "$d/grown"
    mkfs.ext4 -F -q -b 4096 -E "$own" -O orphan_file "$d/live"

    truncate -s 1G "$d/grown"
    sudo mount -o loop "$d/grown" "$mnt"
    sudo resize2fs "$(findmnt -n -o SOURCE "$mnt")"
    head -c 8M /dev/urandom >"$mnt/f"
    sudo umount "$mnt"
    [[ "$(dumpe2fs -h "$d/grown" 2>/dev/null)" =~ Block\ count:\ +262144 ]] || {
        echo "the disk didn't grow" >&2
        return 1
    }

    sudo mount -o loop "$d/live" "$mnt"
    exec 3>"$mnt/open"
    head -c 1M /dev/urandom >&3
    rm "$mnt/open"
    # So that the copy is of one moment.
    sudo fsfreeze -f "$mnt"
    cp --sparse=always "$d/live" "$d/orphan"
    sudo fsfreeze -u "$mnt"
    exec 3>&-
    sudo umount "$mnt"
    rm "$d/live"
    [[ "$(dumpe2fs -h "$d/orphan" 2>/dev/null)" == *orphan_present* ]] || {
        echo "nothing in the orphan file" >&2
        return 1
    }
}
[ "$TEST" != copies_are_judged_in_a_real_vm ] || mounted_disks
mkdir "$DIR/mail"
case "$TEST" in
    *judged_in_a_real_vm) sudo tools/keeper-check-mail-disks.sh "$STALWART" images/stalwart/config.json "$DIR/mail" ;;
    what_a_large_mailbox_costs)
        sudo tools/keeper-check-mail-disks.sh "$STALWART" images/stalwart/config.json "$DIR/mail" \
            "${KEEPER_ONBOX_LETTERS:-30000}"
        ;;
esac

$CARGO build --release -p jkbase-copycheck --target x86_64-unknown-linux-musl
MUSL_BIN="${MUSL_BIN:-$($CARGO metadata --format-version 1 --no-deps |
    python3 -c 'import json,sys; m=json.load(sys.stdin); print(m["target_directory"])')/x86_64-unknown-linux-musl/release}"
FC_DIR="$FC_DIR" MUSL_BIN="$MUSL_BIN" OUT="$DIR/real.lib" tools/build-keeper-check.sh

# unit <name> <lib dir> <layers dir>: the installed units, but for paths, names and the user.
unit() {
    local u="$ID-$1"
    sudo install -d -m 0755 -o root -g root "$2.root"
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
unit capped "$DIR/real.lib" "$LAYERS"
units=(real old-engine no-engine capped)
mkdir "$DIR/probe.lib"
gcc -static -O1 -DPROBE -o "$DIR/probe.lib/start" tools/keeper-check-guests.c
unit probe "$DIR/probe.lib" "$LAYERS"
# The same with a root that isn't one, so the probe is known to see something.
unit probe-host "$DIR/probe.lib" "$LAYERS"
sudo sed -i 's|^RootDirectory=.*|TemporaryFileSystem=/:ro|' "/run/systemd/system/$ID-probe-host@.service"
units+=(probe probe-host)
for mode in hang flood early rubbish lie; do
    mkdir -p "$DIR/$mode.root/dev" "$DIR/$mode.lib"
    gcc -static -O1 -D"${mode^^}" -o "$DIR/$mode.root/init" tools/keeper-check-guests.c
    cp -l "$DIR/real.lib/"{start,firecracker,vmlinux} "$DIR/$mode.lib/"
    truncate -s 8M "$DIR/$mode.lib/check.ext4"
    mkfs.ext4 -F -q -O ^has_journal -d "$DIR/$mode.root" "$DIR/$mode.lib/check.ext4"
    unit "$mode" "$DIR/$mode.lib" "$LAYERS"
    units+=("$mode")
done
# As the installer does it, but whatever the disk is.
KEEPER_BIN="$($CARGO build -p jkbase-keeper --bin jkbase-keeper --message-format json |
    python3 -c 'import json,sys
for m in map(json.loads, sys.stdin):
    if m.get("executable") and m["target"]["name"] == "jkbase-keeper": print(m["executable"])')"
"$KEEPER_BIN" disk-limits --always "$DIR" "$LAYERS" >"$DIR/disk.conf"
for u in capped hang; do
    sudo install -D -m 0644 "$DIR/disk.conf" "/run/systemd/system/$ID-$u@.service.d/10-disk.conf"
done
chmod 0711 "$DIR"
sudo systemctl daemon-reload
for u in "${units[@]}"; do sudo systemctl start "$ID-$u.socket"; done

BIN="$($CARGO test "${PROFILE[@]}" -p jkbase-keeper --lib --no-run --message-format json |
    python3 -c 'import json,sys
for m in map(json.loads, sys.stdin):
    if m.get("executable") and m["target"]["name"] == "jkbase_keeper": print(m["executable"])')"
install -m0755 "$BIN" "$DIR/keeper-test"
install -m0755 "$ENGINE" "$DIR/engine"
# By its whole path: one test's name ends another's, and two at once share the units and the memory.
TEST_PATH="$("$DIR/keeper-test" --list --ignored | sed -n "s/^\(.*::$TEST\): test\$/\1/p")"
[ -n "$TEST_PATH" ] || {
    echo "no test $TEST" >&2
    exit 1
}
{
    echo "KEEPER_ONBOX=$DIR"
    echo "KEEPER_ONBOX_LIVE=$LIVE"
    echo "KEEPER_ONBOX_ENGINE=$DIR/engine"
    env | grep -E '^KEEPER_ONBOX_(MEM|OBJECTS|POSTS)=' || true
} >"$DIR/env"
: >"$DIR/log"
# The keeper's side runs in the keeper's own sandbox too: the real unit, but for who and where, and
# not in the idle I/O class: the test makes its copies in there, and a live object store refuses to
# write as idle (a debug assertion). The check VM's unit keeps its class.
sed -e "s|=jkbase-keeper\$|=$(id -un)|" -e '/^StateDirectory/d' -e '/^IOSchedulingClass=/d' \
    -e "s|^ReadWritePaths=.*|BindPaths=$DIR $LIVE|" -e "s|^MemoryMax=.*|MemoryMax=$KEEPER_MEM|" \
    -e "s|^ExecStart=.*|ExecStart=$DIR/keeper-test $TEST_PATH --exact --ignored --nocapture|" \
    -e "s|^\[Service\]|&\nStandardOutput=append:$DIR/log\nStandardError=append:$DIR/log\nEnvironmentFile=$DIR/env|" \
    tools/units/jkbase-keeper.service |
    sudo tee "/run/systemd/system/$ID-keeper.service" >/dev/null
sudo systemctl daemon-reload
# What the kernel holds a running check to: looked up while the guest that hangs does.
limits_of_hang() {
    local procs cg
    for _ in $(seq 9000); do
        for procs in /sys/fs/cgroup/system.slice/system-*"${ID}"*hang*.slice/*/cgroup.procs; do
            cg="$(dirname "$procs")"
            # (A cgroup's files have no size to go by.) Once its VM runs, so past systemd's own setting up.
            while read -r p; do cat "/proc/$p/comm"; done 2>/dev/null <"$procs" |
                grep -q '^firecracker' || continue
            {
                echo "io.max $(cat "$cg/io.max")"
                while read -r p; do echo "oom $(cat "/proc/$p/oom_score_adj")"; done <"$procs"
            } >"$DIR/limits.new" 2>/dev/null || continue
            mv "$DIR/limits.new" "$DIR/limits"
            return
        done
        sleep 0.1
    done
}
if [ "$TEST" = copies_are_judged_in_a_real_vm ]; then
    limits_of_hang &
    WATCHER=$!
fi
rc=0
sudo systemctl start "$ID-keeper.service" || rc=$?
cat "$DIR/log"
if [ -n "${WATCHER:-}" ]; then
    kill "$WATCHER" 2>/dev/null || true
    wait "$WATCHER" 2>/dev/null || true
    if grep -Eq '^io.max [0-9]+:[0-9]+ rbps=62914560 wbps=62914560 riops=120 wiops=120$' "$DIR/limits" &&
        grep -q '^oom 1000$' "$DIR/limits" && ! grep '^oom' "$DIR/limits" | grep -qv ' 1000$'; then
        echo "ok   the disk cap and the out-of-memory order hold"
    else
        echo "FAIL the unit's limits: $(cat "$DIR/limits" 2>&1)"
        rc=1
    fi
fi
echo "What the units used:"
sudo journalctl -q --no-pager -o cat --since "$SINCE" -u "$ID-real@*" 2>/dev/null |
    grep -i consumed | tail -5 || true
if [ "$rc" != 0 ]; then
    sudo journalctl -q --no-pager -o cat --since "$SINCE" -u "$ID-*" 2>/dev/null | tail -40 || true
fi
exit "$rc"
