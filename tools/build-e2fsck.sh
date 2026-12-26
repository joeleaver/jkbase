#!/usr/bin/env bash
# The e2fsck that judges app disks in the backup keeper's check VM (crates/jkbase-copycheck/src/disk.rs):
# static, as nothing else is in there, and of one version, as the check goes by what it says.
# After a change of version, run that crate's `disk` tests with E2FSCK=<file>.
#
#   tools/build-e2fsck.sh <file>    make it, unless it is there already
set -euo pipefail

VERSION=1.47.4
SHA256=da274408bebbfd13a5a2fc3cfc66e3ffff17c48534673aa67f88d49b99123b96
URL="https://www.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v$VERSION/e2fsprogs-$VERSION.tar.gz"

# What it is made of and how: this script says both.
STAMP="$(sha256sum <"$0" | cut -d' ' -f1)"
OUT="$(realpath -m "${1:?where to put it}")"
[ "$(cat "$OUT.version" 2>/dev/null)" = "$STAMP" ] && [ -x "$OUT" ] && exit 0

WORK="$(mktemp -d "${TMPDIR:-/var/tmp}/e2fsck.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
mkdir "$WORK/src" "$WORK/build"
curl -fsSL --retry 3 --max-time 300 -o "$WORK/src.tar.gz" "$URL"
echo "$SHA256  $WORK/src.tar.gz" | sha256sum -c --quiet
tar -xzf "$WORK/src.tar.gz" -C "$WORK/src" --strip-components=1

cd "$WORK/build"
{
    CFLAGS="-O2 -g0" LDFLAGS=-static ../src/configure --disable-nls --disable-debugfs --disable-imager \
        --disable-resizer --disable-defrag --disable-e2initrd-helper --disable-uuidd --without-libarchive &&
        make -j"$(nproc)" libs &&
        make -C e2fsck e2fsck
} >"$WORK/log" 2>&1 || {
    tail -30 "$WORK/log" >&2
    exit 1
}
strip e2fsck/e2fsck
file e2fsck/e2fsck | grep -q 'statically linked' || {
    echo "e2fsck is not statically linked" >&2
    exit 1
}
mkdir -p "$(dirname "$OUT")"
rm -f "$OUT.version"
install -m0755 e2fsck/e2fsck "$OUT.new"
mv -f "$OUT.new" "$OUT"
echo "$STAMP" >"$OUT.version"
echo "[e2fsck] $VERSION at $OUT"
