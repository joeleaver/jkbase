#!/usr/bin/env bash
# Ship a locally baked mail layer (ONLY=stalwart tools/build-base-layer.sh) to a running host,
# additively, as ship-rhypedb-layer.sh does the managed-DB one.
#
#   tools/ship-stalwart-layer.sh [--dry-run] [--data-dir DIR] <ssh-target>
#
# Any failure stops before the manifest moves:
#   1. checks the blob `runtimes.stalwart` names here: its hash, and its dm-verity tree against the
#      recorded root (the guest pins that root);
#   2. copies it into {data-dir}/baselayers, root:root 0444, and hashes it again there;
#   3. swaps `runtimes.stalwart` alone in the host's platform.json (platform-json-swap.py: backup,
#      every other entry unchanged, atomic).
# Nothing restarts, and the old blob stays. Keep the source archive the entry names
# (docs/mail-layer.md): it is owed to the layer's users.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
STORE="${STORE:-$REPO_ROOT/.firecracker/baselayers}"
DATA_DIR="/var/jkbase"
DRY_RUN=0
TARGET=""
usage() { sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; }
while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run)  DRY_RUN=1; shift ;;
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
      e["source_commit"], e["source_sha256"])
PY
)"
read -r FILE HEX ROOT DSIZE COMMIT SOURCE <<<"$facts"
BLOB="$STORE/$FILE"
echo "[ship] mail layer sha256:$HEX, from source archive $COMMIT (sha256:$SOURCE)"
[ "$(sha256sum "$BLOB" | cut -d' ' -f1)" = "$HEX" ] || { echo "[ship] $BLOB sha256 != content address" >&2; exit 1; }
veritysetup verify --hash-offset="$DSIZE" "$BLOB" "$BLOB" "$ROOT" \
    || { echo "[ship] $BLOB dm-verity tree does not verify against root $ROOT" >&2; exit 1; }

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
scp -q "$BLOB" "$WORK/stalwart-entry.json" "$REPO_ROOT/tools/platform-json-swap.py" "$TARGET:$REMOTE_TMP/"
ssh "$TARGET" "bash -s" -- "$REMOTE_TMP" "$DATA_DIR/baselayers" "$FILE" "$HEX" <<'REMOTE'
set -euo pipefail
TMP="$1" STORE="$2" FILE="$3" HEX="$4"
if ! sudo test -f "$STORE/$FILE" || [ "$(sudo sha256sum "$STORE/$FILE" | cut -d' ' -f1)" != "$HEX" ]; then
    sudo install -o root -g root -m0444 "$TMP/$FILE" "$STORE/$FILE"
fi
sudo python3 "$TMP/platform-json-swap.py" --backup "$STORE/platform.json" stalwart "$TMP/stalwart-entry.json"
REMOTE
echo "[ship] done"
