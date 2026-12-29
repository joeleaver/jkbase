#!/usr/bin/env bash
# Pack the complete source of the mail server one layer runs: our Stalwart, every dependency, and
# how to build it. The layer is built from this archive (build.sh), so it can't lack anything, and
# it is what the AGPL has us offer to whoever uses the server over a network
# (docs/managed-mailboxes-design.md §8.4). publish-source.sh publishes it.
#
#   tools/stalwart/source-archive.sh <stalwart-checkout> <commit> <out-dir>
#
# The checkout is the operator's own; nothing here says where it comes from. Needs the network, for
# the dependencies. Prints the archive's path. The same commit gives the same bytes
# with the same tools/stalwart, tags in the checkout and zstd: publish the very file that was built.
set -euo pipefail

[ $# = 3 ] || { sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }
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

# What serves upstream's own repository: workflows, forms, its web address, its logo, how to report
# to it or contribute, and installers and images of its builds. None of it is part of the server.
(cd "$SRC" && rm -rf .github CNAME AGENTS.md CONTRIBUTING.md SECURITY*.md img install.sh \
    Dockerfile* docker-bake.hcl .dockerignore)

VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$SRC/crates/main/Cargo.toml" | head -1)"
BASE="$(git -C "$REPO" describe --tags --abbrev=0 --match 'v[0-9]*' "$COMMIT")"
sed -e "s/@COMMIT@/$COMMIT/g" -e "s/@VERSION@/$VERSION/g" -e "s/@BASE@/$BASE/g" \
    "$(dirname "$0")/source-readme.md" >"$SRC/README.md"

cat >"$SRC/rust-toolchain.toml" <<TOML
[toolchain]
channel = "$RUST"
targets = ["x86_64-unknown-linux-musl"]
profile = "minimal"
TOML
cat >"$SRC/BUILD.md" <<MD
# Building this server

This is the source of a modified Stalwart (commit \`$COMMIT\` of our copy), without the parts under
Stalwart's enterprise licence alone. The release archive also has the source of every library it
uses, in \`vendor/\`; the repository doesn't, and cargo downloads them, in
the versions \`Cargo.lock\` names. The program is the same.

It needs Linux on x86-64, [rustup](https://rustup.rs) (which fetches Rust $RUST by itself), a C
compiler, \`musl-gcc\` and \`cmake\`; on Debian or Ubuntu
\`apt install build-essential musl-tools cmake\`. From the archive, no other download. Then:

    ./build.sh

The program is \`target/x86_64-unknown-linux-musl/release/stalwart\`.
MD
cat >"$SRC/build.sh" <<'SH'
#!/bin/sh
# See BUILD.md. Arguments go to cargo, as `-j 4`.
set -eu
cd "$(dirname "$0")"
[ ! -d vendor ] || set -- --offline "$@"
exec cargo build --release --locked --target x86_64-unknown-linux-musl \
    -p stalwart --no-default-features --features rhypedb "$@"
SH
chmod 0755 "$SRC/build.sh"

# AGPL section 5: that it was changed, and when. After all of ours is written.
python3 -I "$(dirname "$0")/source-changes.py" "$REPO" "$BASE" "$COMMIT" "$SRC" >"$WORK/CHANGES.md"
mv "$WORK/CHANGES.md" "$SRC/CHANGES.md"

echo "source-archive: collecting the dependencies" >&2
(cd "$SRC" && cargo "+$RUST" vendor --locked --versioned-dirs vendor >"$WORK/vendor.toml" 2>"$WORK/vendor.log") ||
    { tail -5 "$WORK/vendor.log" >&2; exit 1; }
mkdir -p "$SRC/.cargo"
# publish-source.sh cuts here for the repository, which has no vendor/.
{ echo; echo "# The libraries in vendor/:"; cat "$WORK/vendor.toml"; } >>"$SRC/.cargo/config.toml"

# Same commit, same bytes: names in order, the commit's time, nobody's user.
TIME="$(git -C "$REPO" show -s --format=%ct "$COMMIT")"
chmod -R u=rwX,go=rX "$SRC"
tar c -C "$WORK" --sort=name --mtime="@$TIME" --owner=0 --group=0 --numeric-owner \
    --format=gnu "$NAME" | zstd -q -T4 -15 -f -o "$OUT/$NAME.tar.zst"
echo "$OUT/$NAME.tar.zst"
