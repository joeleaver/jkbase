#!/usr/bin/env bash
# Ship a locally baked mail layer (ONLY=stalwart tools/build-base-layer.sh) to a running host,
# additively, as ship-rhypedb-layer.sh does the managed-DB one.
#
#   tools/ship-stalwart-layer.sh [--dry-run] [--unpublished-for-operator] [--data-dir DIR] <ssh-target>
#
# Any failure stops before the manifest moves:
#   1. checks the blob `runtimes.stalwart` names here: its hash, and its dm-verity tree against the
#      recorded root (the guest pins that root); and that anyone can download the source it was
#      built from, which its users are owed (tools/stalwart/source-published.sh);
#   2. copies it into {data-dir}/baselayers, root:root 0444, and hashes it again there. Beside it goes
#      a record of its source, <blob>.source.json, from which each mail VM's source address is made;
#   3. swaps `runtimes.stalwart` alone in the host's platform.json (platform-json-swap.py: backup,
#      every other entry unchanged, atomic).
# With --unpublished-for-operator a layer whose source isn't published goes too, and its record says so:
# the server then starts it only on an offer to give the source on request (docs/mail-vm.md). Ship it again once
# the source is out, and the record is put right; it never goes back.
# Nothing restarts, and the old blob stays. Keep the source archive the entry names
# (docs/mail-layer.md): it is owed to the layer's users.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STORE="${STORE:-$REPO_ROOT/.firecracker/baselayers}"
DATA_DIR="/var/jkbase"
DRY_RUN=0
UNPUBLISHED=0
TARGET=""
usage() { sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run)  DRY_RUN=1; shift ;;
        --unpublished-for-operator) UNPUBLISHED=1; shift ;;
        --data-dir) DATA_DIR="${2:?--data-dir needs a value}"; shift 2 ;;
        -h|--help)  usage; exit 0 ;;
        -*)         echo "unknown flag: $1" >&2; exit 1 ;;
        *)          TARGET="$1"; shift ;;
    esac
done
[ -n "$TARGET" ] || { usage >&2; exit 1; }
# It goes through the remote shell.
[[ "$DATA_DIR" =~ ^/[A-Za-z0-9._/-]+$ ]] || { echo "odd --data-dir: $DATA_DIR" >&2; exit 1; }
command -v veritysetup >/dev/null || { echo "veritysetup not found — apt-get install cryptsetup-bin" >&2; exit 1; }

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
facts="$(python3 - "$STORE/platform.json" "$WORK/stalwart-entry.json" <<'PY'
import json, sys
e = json.load(open(sys.argv[1]))["runtimes"].get("stalwart")
if not e:
    sys.exit("[ship] no mail layer in this store: run ONLY=stalwart tools/build-base-layer.sh")
json.dump(e, open(sys.argv[2], "w"), indent=2)
print(e["file"], e["digest"].removeprefix("sha256:"), e["verity"]["root_hash"], e["verity"]["data_size"],
      e["source_commit"], e["source_sha256"], e["engine_version"])
PY
)"
read -r FILE HEX ROOT DSIZE COMMIT SOURCE VERSION <<<"$facts"
BLOB="$STORE/$FILE"
echo "[ship] mail layer sha256:$HEX, from source archive $COMMIT (sha256:$SOURCE)"
[ "$(sha256sum "$BLOB" | cut -d' ' -f1)" = "$HEX" ] || { echo "[ship] $BLOB sha256 != content address" >&2; exit 1; }
veritysetup verify --hash-offset="$DSIZE" "$BLOB" "$BLOB" "$ROOT" \
    || { echo "[ship] $BLOB dm-verity tree does not verify against root $ROOT" >&2; exit 1; }
PUBLISHED=true
if ! "$REPO_ROOT/tools/stalwart/source-published.sh" "$COMMIT" "$VERSION" "$SOURCE"; then
    [ "$UNPUBLISHED" = 1 ] ||
        { echo "[ship] its source isn't published (docs/mail-layer.md): not shipped" >&2; exit 1; }
    PUBLISHED=false
    echo "[ship] SOURCE NOT PUBLISHED: this layer will start only on an offer to give it on request (docs/mail-vm.md)" >&2
fi
RECORD="${FILE%.erofs}.source.json"
printf '{"version": "%s", "commit": "%s", "sha256": "%s", "published": %s}\n' \
    "$VERSION" "$COMMIT" "$SOURCE" "$PUBLISHED" >"$WORK/$RECORD"

now="$(ssh "$TARGET" sudo python3 - "$DATA_DIR/baselayers/platform.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))["runtimes"].get("stalwart", {}).get("digest", "(none)"))
PY
)"
echo "[ship] on the host now: $now"
[ "$DRY_RUN" = 0 ] || { echo "[ship] --dry-run: nothing copied or swapped"; exit 0; }

REMOTE_TMP="$(ssh "$TARGET" mktemp -d)"
trap 'rm -rf "$WORK"; ssh "$TARGET" rm -rf "$REMOTE_TMP" >/dev/null 2>&1 || true' EXIT
echo "[ship] copying $(stat -c%s "$BLOB") bytes to $TARGET"
scp -q "$BLOB" "$WORK/$RECORD" "$WORK/stalwart-entry.json" "$REPO_ROOT/tools/platform-json-swap.py" "$TARGET:$REMOTE_TMP/"
ssh "$TARGET" "bash -s" -- "$REMOTE_TMP" "$DATA_DIR/baselayers" "$FILE" "$HEX" "$RECORD" "$PUBLISHED" <<'REMOTE'
set -euo pipefail
TMP="$1" STORE="$2" FILE="$3" HEX="$4" RECORD="$5" PUBLISHED="$6"
if ! sudo test -f "$STORE/$FILE" || [ "$(sudo sha256sum "$STORE/$FILE" | cut -d' ' -f1)" != "$HEX" ]; then
    sudo install -o root -g root -m0444 "$TMP/$FILE" "$STORE/$FILE"
fi
# Before the manifest names the layer. What was published stays so, though it couldn't be reached today.
if [ "$PUBLISHED" = true ] || ! sudo test -f "$STORE/$RECORD"; then
    sudo install -o root -g root -m0444 "$TMP/$RECORD" "$STORE/$RECORD.new"
    sudo mv "$STORE/$RECORD.new" "$STORE/$RECORD"
fi
sudo cat "$STORE/$RECORD"
sudo python3 "$TMP/platform-json-swap.py" --backup "$STORE/platform.json" stalwart "$TMP/stalwart-entry.json"
REMOTE
echo "[ship] done"
