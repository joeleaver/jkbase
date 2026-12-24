#!/usr/bin/env bash
# Build the mail server from its source archive (source-archive.sh) and from nothing else: the
# archive is shown to be complete by every build. About 20 minutes on 12 cores.
#
#   tools/stalwart/build.sh <archive> <out-dir> [cargo flags, as -j 4]
#
# Leaves <out-dir>/stalwart, a static program, and <out-dir>/build.json, which says what it was
# built from.
set -euo pipefail

[ $# -ge 2 ] || { sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//' >&2; exit 1; }
ARCHIVE="$(realpath "$1")" OUT="$2"
shift 2
mkdir -p "$OUT"
OUT="$(realpath "$OUT")"
NAME="$(basename "$ARCHIVE" .tar.zst)"
COMMIT="${NAME#stalwart-source-}"
[[ "$COMMIT" =~ ^[0-9a-f]{40}$ ]] || { echo "build: $ARCHIVE names no commit" >&2; exit 1; }

WORK="${WORK:-$OUT/work}"
rm -rf "$WORK"
mkdir -p "$WORK"
zstd -dcq "$ARCHIVE" | tar x -C "$WORK"
SRC="$WORK/$NAME"
[ -z "$(find "$WORK" -mindepth 1 -maxdepth 1 ! -name "$NAME")" ] || { echo "build: more in the archive than $NAME" >&2; exit 1; }

# A cargo home of its own, so that neither this machine's cargo settings nor its downloaded
# libraries take part.
export CARGO_HOME="$WORK/cargo-home" CARGO_TARGET_DIR="$SRC/target"
unset RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_BUILD_RUSTFLAGS RUSTC_WRAPPER RUSTUP_TOOLCHAIN
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
"$SRC/build.sh" "$@"
BIN="$SRC/target/x86_64-unknown-linux-musl/release/stalwart"

"$(dirname "$0")/check-program.sh" "$BIN"
install -m0755 "$BIN" "$OUT/stalwart"
python3 -I - "$OUT/build.json" "$COMMIT" "$(sha256sum "$ARCHIVE" | cut -d' ' -f1)" \
    "$("$BIN" --version)" "$(sha256sum "$BIN" | cut -d' ' -f1)" <<'PY'
import json, sys
path, commit, archive, version, program = sys.argv[1:]
with open(path, "w") as f:
    json.dump({"version": version, "commit": commit, "source_sha256": archive,
               "program_sha256": program}, f, indent=2)
    f.write("\n")
PY
rm -rf "$WORK"
cat "$OUT/build.json"
