#!/usr/bin/env bash
# Pack the complete source of the mail server one layer runs: our Stalwart, every dependency, and
# how to build it. The layer is built from this archive (build.sh), so it can't lack anything, and
# it is what the AGPL has us offer to whoever uses the server over a network
# (docs/managed-mailboxes-design.md §8.4).
#
#   tools/stalwart/source-archive.sh <stalwart-checkout> <commit> <out-dir>
#
# The checkout is the operator's own; nothing here says where it comes from. Needs the network, for
# the dependencies. Prints the archive's path; the same commit gives the same bytes.
set -euo pipefail

[ $# = 3 ] || { sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }
REPO="$1" OUT="$3"
# The compiler the archive names. Bump on purpose: it changes the program.
RUST=1.100.1
COMMIT="$(git -C "$REPO" rev-parse --verify "$2^{commit}")"
NAME="stalwart-source-$COMMIT"
mkdir -p "$OUT"
OUT="$(realpath "$OUT")"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
SRC="$WORK/$NAME"
mkdir "$SRC"
git -C "$REPO" archive "$COMMIT" | tar x -C "$SRC"

# Code under Stalwart's enterprise licence alone may not be passed on, nor used: whole files, and
# marked parts of others. Upstream's own tool takes both out.
python3 "$SRC/resources/scripts/ossify.py" "$SRC/crates" >"$WORK/ossify.log" ||
    { tail -5 "$WORK/ossify.log" >&2; exit 1; }
rm "$SRC/resources/scripts/ossify.py"
if grep -rlE 'SPDX-License-Identifier: *LicenseRef-SEL' "$SRC" >"$WORK/left"; then
    echo "source-archive: still under the enterprise licence alone:" >&2
    head "$WORK/left" >&2
    exit 1
fi

cat >"$SRC/rust-toolchain.toml" <<TOML
[toolchain]
channel = "$RUST"
targets = ["x86_64-unknown-linux-musl"]
profile = "minimal"
TOML
cat >"$SRC/BUILD.md" <<MD
# Building this server

This is the complete source of the mail server that named this archive: a modified Stalwart
(commit \`$COMMIT\` of our copy), without the parts under Stalwart's enterprise licence, and in
\`vendor/\` the source of every library it uses. The licences are in \`LICENSES/\` and in each
library's folder.

It needs Linux on x86-64, [rustup](https://rustup.rs) (which fetches Rust $RUST by itself), a C
compiler, \`musl-gcc\` and \`cmake\`; on Debian or Ubuntu
\`apt install build-essential musl-tools cmake\`. No other download. Then:

    ./build.sh

The program is \`target/x86_64-unknown-linux-musl/release/stalwart\`.
MD
cat >"$SRC/build.sh" <<'SH'
#!/bin/sh
# See BUILD.md. Arguments go to cargo, as `-j 4`.
set -eu
cd "$(dirname "$0")"
exec cargo build --release --locked --offline --target x86_64-unknown-linux-musl \
    -p stalwart --no-default-features --features rhypedb "$@"
SH
chmod 0755 "$SRC/build.sh"

echo "source-archive: collecting the dependencies" >&2
(cd "$SRC" && cargo "+$RUST" vendor --locked --versioned-dirs vendor >"$WORK/vendor.toml" 2>"$WORK/vendor.log") ||
    { tail -5 "$WORK/vendor.log" >&2; exit 1; }
mkdir -p "$SRC/.cargo"
{ echo; cat "$WORK/vendor.toml"; } >>"$SRC/.cargo/config.toml"

# Same commit, same bytes: names in order, the commit's time, nobody's user.
TIME="$(git -C "$REPO" show -s --format=%ct "$COMMIT")"
chmod -R u=rwX,go=rX "$SRC"
tar c -C "$WORK" --sort=name --mtime="@$TIME" --owner=0 --group=0 --numeric-owner \
    --format=gnu "$NAME" | zstd -q -T4 -15 -f -o "$OUT/$NAME.tar.zst"
echo "$OUT/$NAME.tar.zst"
