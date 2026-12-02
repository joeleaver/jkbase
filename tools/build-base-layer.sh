#!/usr/bin/env bash
# Build the shared, content-addressed runtime LAYERS for the layered runtime (WS2/WS4):
#   - base       : minimal Wolfi glibc rootfs from images/apko/run-base.apko.yaml,
#                  shared by every app/language (Bun's binary is NOT here).
#   - bun runtime: just /opt/bun/bin/bun, shared across all apps on a given Bun
#                  version (so a Bun bump never re-ships per deploy — dedup holds).
#   - node/rust/python/go runtimes: each language's apko closure, delta'd against base.
#   - rhypedb    : the managed-DB engine + ONNX Runtime + its embedding model, over the
#                  run-rhypedb closure delta (see bake_rhypedb_layer).
#
# Each layer becomes a content-addressed erofs blob `sha256-<hex>.erofs` in the
# host layer store, matching the in-VM app-layer exporter (mkfs.erofs -zlz4hc).
# At the host level the load-bearing integrity is the recorded sha256, which the host
# re-verifies before attaching a blob to a tenant VM (fs-verity on the store blob is
# enabled best-effort as extra defense-in-depth). Each shared layer ALSO carries an
# appended dm-verity Merkle tree, so the in-guest agent integrity-verifies every block
# read at runtime (see pack_layer + crates/jkbase-agent/src/dmverity.rs). A `platform.json`
# records the current base + per-language runtime digests + verity params so the host can
# inject them ahead of the per-deploy app layer.
#
# COUPLING: stamping dm-verity into platform.json here REQUIRES the agent rootfs to ship
# `veritysetup` (the run-agent image) — else the verity-mapped layers fail closed and no
# layered server starts. tools/deploy-server.sh rebuilds the rootfs every deploy, so the
# standard path stays coupled; don't bake verity here without also refreshing the rootfs.
#
# Host tooling (NOT in the VM): apko + erofs-utils (mkfs.erofs, fsck.erofs) + fsverity-utils +
# rsync + python3.
#   tools/install-image-tools.sh installs them.
#
# Usage: tools/build-base-layer.sh   (override via env: STORE, BASE_CONFIG, BUN_BIN, BUN_VER)
#
# ONLY=rhypedb tools/build-base-layer.sh — re-bake JUST the managed-DB engine layer from
# $RHYPEDB_BIN (+ $RHYPEDB_EMBED_DIR) and swap ONLY `runtimes.rhypedb` in the EXISTING
# platform.json. A rhypedb upgrade must not re-bake the other layers: a full bake drifts every
# base/runtime digest, and a store carrying that drift re-plans every tenant onto new blobs.
# The engine layer is a delta over base, so this mode extracts the base blob platform.json
# ALREADY names (hash-checked first) and deltas + closure-checks against that — the base the
# engine will actually run on, not whatever the committed lock would stage today. The old
# engine blob is left in the store (deployed metadata images pin it by name until they
# redeploy; the host's boot GC reaps it once nothing does). tools/ship-rhypedb-layer.sh ships
# the result to a host.
set -euo pipefail
ONLY="${ONLY:-}"
case "$ONLY" in ""|rhypedb) ;; *) echo "ONLY must be empty or 'rhypedb' (got '$ONLY')" >&2; exit 1 ;; esac

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BASE_CONFIG="${BASE_CONFIG:-$REPO_ROOT/images/apko/run-base.apko.yaml}"
NODE_CONFIG="${NODE_CONFIG:-$REPO_ROOT/images/apko/run-node.apko.yaml}"
RUST_CONFIG="${RUST_CONFIG:-$REPO_ROOT/images/apko/run-rust.apko.yaml}"
PYTHON_CONFIG="${PYTHON_CONFIG:-$REPO_ROOT/images/apko/run-python.apko.yaml}"
GO_CONFIG="${GO_CONFIG:-$REPO_ROOT/images/apko/run-go.apko.yaml}"
RHYPEDB_CONFIG="${RHYPEDB_CONFIG:-$REPO_ROOT/images/apko/run-rhypedb.apko.yaml}"
STORE="${STORE:-$REPO_ROOT/.firecracker/baselayers}"
BUN_BIN="${BUN_BIN:-$REPO_ROOT/.firecracker/assets/bun}"
BUN_VER="${BUN_VER:-1.3.14}"
# The managed-DB (RhypeDB) server binary — a glibc-dynamic `onnx-dynamic` build of
# rhypedb-server — and its embedding assets (ONNX Runtime + the pinned embedding model, see
# tools/rhypedb-embed-assets.json), both staged by tools/install-image-tools.sh (RHYPEDB=1).
# See docs/managed-rhypedb-design.md §2.8.
RHYPEDB_BIN="${RHYPEDB_BIN:-$REPO_ROOT/.firecracker/assets/rhypedb-server}"
RHYPEDB_EMBED_DIR="${RHYPEDB_EMBED_DIR:-$REPO_ROOT/.firecracker/assets/rhypedb-embed}"
WORK="${WORK:-$REPO_ROOT/.firecracker/work/base-layer}"
export PATH="$HOME/.local/bin:$PATH"

command -v mkfs.erofs >/dev/null || { echo "mkfs.erofs not found — apt-get install erofs-utils" >&2; exit 1; }
command -v veritysetup >/dev/null || { echo "veritysetup not found — apt-get install cryptsetup-bin (dm-verity hash tree)" >&2; exit 1; }
[ -f "$RHYPEDB_BIN" ] || { echo "rhypedb-server binary missing at $RHYPEDB_BIN — run RHYPEDB=1 tools/install-image-tools.sh" >&2; exit 1; }
python3 "$REPO_ROOT/tools/fetch-rhypedb-embed-assets.py" verify "$RHYPEDB_EMBED_DIR" \
    || { echo "rhypedb embedding assets missing/drifted at $RHYPEDB_EMBED_DIR — run RHYPEDB=1 tools/install-image-tools.sh" >&2; exit 1; }
command -v apko >/dev/null || { echo "apko not found — run tools/install-image-tools.sh" >&2; exit 1; }
command -v rsync >/dev/null || { echo "rsync not found — apt-get install rsync (runtime-layer delta)" >&2; exit 1; }
if [ "$ONLY" = rhypedb ]; then
    [ -f "$STORE/platform.json" ] || { echo "ONLY=rhypedb swaps one entry of an existing $STORE/platform.json — none found (run a full bake first)" >&2; exit 1; }
    command -v fsck.erofs >/dev/null || { echo "fsck.erofs not found — apt-get install erofs-utils (extracts the deployed base)" >&2; exit 1; }
else
    [ -f "$BUN_BIN" ] || { echo "bun binary missing at $BUN_BIN — run tools/install-image-tools.sh" >&2; exit 1; }
fi

# The delta + overlay scheme's load-bearing assumption: base and every per-language
# runtime closure must link the SAME glibc/ld-linux/libgcc. Base's libs are what is
# actually present at runtime (the runtimes' identical copies are delta'd out), so a
# runtime lockfile that drifted to a newer ABI would link symbols base can't satisfy.
# The lockfiles are regenerated independently, so assert they agree before baking.
python3 - "${BASE_CONFIG%.yaml}.lock.json" "${NODE_CONFIG%.yaml}.lock.json" "${RUST_CONFIG%.yaml}.lock.json" "${PYTHON_CONFIG%.yaml}.lock.json" "${GO_CONFIG%.yaml}.lock.json" "${RHYPEDB_CONFIG%.yaml}.lock.json" <<'PY' || { echo "[lib-check] runtime lockfiles disagree with base on glibc/ld-linux/libgcc — regenerate all run-*.apko.lock.json together" >&2; exit 1; }
import json, sys
LIBS = ("glibc", "ld-linux", "libgcc")
def vers(path):
    try: d = json.load(open(path))
    except Exception: return None
    pkgs = {p["name"]: p["version"] for p in d.get("contents", {}).get("packages", [])}
    return {l: pkgs[l] for l in LIBS if l in pkgs}
base = vers(sys.argv[1])
if not base:
    sys.exit(0)  # unlocked base build: nothing pinned to compare
bad = False
for name, path in zip(("node", "rust", "python", "go", "rhypedb"), sys.argv[2:]):
    rv = vers(path) or {}
    for lib, v in rv.items():
        if lib in base and base[lib] != v:
            print(f"[lib-check] MISMATCH {lib}: base={base[lib]} {name}={v}", file=sys.stderr)
            bad = True
sys.exit(1 if bad else 0)
PY

rm -rf "$WORK"
mkdir -p "$WORK" "$STORE"

# pack <stage_dir> <name> -> sets globals PACK_DIGEST PACK_FILE PACK_SIZE PACK_VERITY
#                                          PACK_ROOT_HASH PACK_SALT PACK_DATA_SIZE
pack_layer() {
    local stage="$1" name="$2"
    local tmp="$WORK/$name.erofs"
    # Deterministic per-layer UUID (derived from the layer name) pinned into BOTH the
    # erofs superblock (-U) and the dm-verity superblock (--uuid). Without this, mkfs.erofs
    # embeds a RANDOM filesystem UUID and `veritysetup format` a RANDOM tree UUID, either of
    # which churns the whole-blob sha256 (= the content address `sha256-<hex>.erofs`) on
    # every bake — defeating the cross-tenant layer-store dedup that is a primary design
    # driver. Same name -> same UUID -> a re-bake of unchanged content is byte-identical.
    local uuid
    uuid="$(printf '%s' "jkbase-layer-$name" | sha256sum | cut -c1-32 \
        | sed -E 's/(.{8})(.{4})(.{4})(.{4})(.{12})/\1-\2-\3-\4-\5/')"
    # -zlz4hc matches crates/jkbuild/src/export.rs::pack_layer_erofs; --all-root
    # normalizes ownership; -T 0 + --mkfs-time pins the image BUILD time only (file mtimes
    # still come from the stage — see pin_stage_mtimes) + -U (UUID pinned) for a
    # reproducible, content-stable blob. Run as root: the trusted base preserves Wolfi's
    # intended perms (some dirs are non-readable to a non-owner), which root can still read.
    sudo mkfs.erofs -zlz4hc --all-root -T 0 --mkfs-time -U "$uuid" "$tmp" "$stage" >/dev/null
    sudo chown "$(id -u):$(id -g)" "$tmp"

    # --- dm-verity: append a Merkle hash tree so the in-guest agent can integrity-verify
    # EVERY block read of this SHARED layer (a poisoned base/runtime would hit every
    # tenant). The blob becomes one file `[ erofs data | hash tree ]`; the tree starts at
    # the 4096-aligned data size (block-aligned per dm-verity). Salt (= sha256(erofs data))
    # and UUID (pinned above) are deterministic, so the formatted blob stays a pure function
    # of its content — no build-time randomness churns the content-addressed store. The host
    # records root_hash/salt/data_size in platform.json; the guest pins root_hash at
    # activation, which also covers the on-blob verity superblock (so its salt/geometry/UUID
    # can't be forged). See crates/jkbase-agent/src/dmverity.rs.
    local erofs_size data_size
    erofs_size="$(stat -c%s "$tmp")"
    data_size=$(( (erofs_size + 4095) / 4096 * 4096 ))
    # Zero-pad the erofs up to the 4096 boundary where the hash tree will live; erofs
    # ignores the trailing padding (it reads only its own superblock-described blocks).
    [ "$data_size" -gt "$erofs_size" ] && truncate -s "$data_size" "$tmp"
    PACK_SALT="$(sha256sum "$tmp" | cut -d' ' -f1)"
    PACK_DATA_SIZE="$data_size"
    PACK_ROOT_HASH="$(veritysetup format \
        --data-block-size=4096 --hash-block-size=4096 \
        --hash-offset="$data_size" --salt="$PACK_SALT" --uuid="$uuid" \
        "$tmp" "$tmp" | awk '/Root hash:/ {print $NF}')"
    # Strict 64-hex guard: a parse drift (veritysetup format change, trailing annotation)
    # must abort the bake, never record a truncated/wrong root that silently fails every
    # layered server at boot.
    [[ "$PACK_ROOT_HASH" =~ ^[0-9a-f]{64}$ ]] || { echo "[$name] veritysetup root hash not 64-hex: '$PACK_ROOT_HASH'" >&2; exit 1; }

    # Content address = sha256 of the WHOLE blob (erofs data + appended tree); this is
    # what the host re-verifies before attaching, composing with the guest's per-read
    # dm-verity check.
    local hex
    hex="$(sha256sum "$tmp" | cut -d' ' -f1)"
    PACK_DIGEST="sha256:$hex"
    PACK_FILE="sha256-$hex.erofs"
    PACK_SIZE="$(stat -c%s "$tmp")"
    install -Dm0444 "$tmp" "$STORE/$PACK_FILE"
    # fs-verity: defense-in-depth on the host blob; harmless if the store fs lacks
    # the verity feature — the sha256 digest is the actual integrity guarantee.
    if sudo fsverity enable "$STORE/$PACK_FILE" >/dev/null 2>&1; then
        PACK_VERITY=true
    else
        PACK_VERITY=false
    fi
    echo "[layer] $name -> $PACK_FILE ($PACK_SIZE bytes, fs-verity=$PACK_VERITY, dm-verity root=${PACK_ROOT_HASH:0:16}… data_size=$PACK_DATA_SIZE)"
}

# stage_oci <apko_config> <name> <dest_dir> — apko-build the config (with its committed
# lockfile when present: the rolling Wolfi repo would otherwise drift the digests run to run)
# and apply its ordered layer tarballs into <dest_dir> (device nodes skipped — non-root).
stage_oci() {
    local config="$1" name="$2" dest="$3"
    echo "[$name] apko build $config"
    local lock="${config%.yaml}.lock.json"
    local lock_arg=()
    [ -f "$lock" ] && lock_arg=(--lockfile "$lock")
    local oci="$WORK/$name-oci.tar"
    apko build "$config" "jkbase-$name:latest" "$oci" --arch x86_64 "${lock_arg[@]}" >/dev/null
    rm -rf "$dest"; mkdir -p "$dest"
    local oci_layers
    oci_layers="$(tar xf "$oci" -O manifest.json |
        python3 -c 'import json,sys; print("\n".join(json.load(sys.stdin)[0]["Layers"]))')"
    for layer in $oci_layers; do
        tar xf "$oci" -O "$layer" |
            tar xz -C "$dest" --no-same-owner --exclude='dev/*' --exclude='./dev/*'
    done
}

# stage_base — the shared Wolfi base rootfs into $BASE_STAGE (apko run-base + the FHS
# skeleton). Regenerate its lock with:
#   apko lock "$BASE_CONFIG" --arch x86_64 --output "${BASE_CONFIG%.yaml}.lock.json"
stage_base() {
    BASE_STAGE="$WORK/base-stage"
    stage_oci "$BASE_CONFIG" "base" "$BASE_STAGE"
    # Mountpoints the layered runtime composes/pivots into (overlay needs the dirs to
    # exist in some layer; the base is the right home for the FHS skeleton + /app + /opt).
    mkdir -p "$BASE_STAGE"/{proc,sys,dev,tmp,run,var,etc,app,opt}
}

# stage_runtime_delta <apko_config> <layer_name> -> sets DELTA. Builds the apko rootfs for a
# per-language runtime and DELTAs it against the shared base stage ($BASE_STAGE) so only
# files NOT byte-identical to base survive (glibc &c. come from the base layer at overlay
# time, not re-shipped).
stage_runtime_delta() {
    local config="$1" name="$2"
    local full="$WORK/$name-full"
    stage_oci "$config" "$name" "$full"
    # Delta against the shared base: rsync skips any file byte-identical to the one
    # under $BASE_STAGE, leaving only this runtime's additions (node + its libs; or
    # just libgcc_s.so.1 for rust). Keeps the base's glibc unduplicated.
    DELTA="$WORK/$name-delta"
    rm -rf "$DELTA"; mkdir -p "$DELTA"
    rsync -a --compare-dest="$BASE_STAGE/" "$full/" "$DELTA/"
    # The delta is this language's ADDITIONS over base. Strip files that base owns or
    # that are build-only metadata, so the runtime layer never SHADOWS base with a
    # stale/regressed copy and never ships dead weight:
    #   - system identity (passwd/group/shadow): base declares the `app` account; a
    #     runtime image without it would otherwise shadow base and drop that user.
    #   - ld.so.cache: base's is the authoritative superset; ld.so path-search still
    #     finds THIS layer's own libs, so a smaller per-runtime cache only regresses.
    #   - apk db / sbom / apko metadata: build provenance, useless at runtime.
    #   - C/C++ dev headers: build-time only (nodejs-minimal still bundles them).
    rm -rf "$DELTA"/etc/passwd "$DELTA"/etc/group "$DELTA"/etc/shadow \
           "$DELTA"/etc/ld.so.cache "$DELTA"/etc/apko.json "$DELTA"/etc/apk \
           "$DELTA"/lib/apk "$DELTA"/usr/lib/apk "$DELTA"/var/lib/db/sbom \
           "$DELTA"/usr/include 2>/dev/null || true
    # Prune the empty directory skeleton rsync/strip leave behind (the overlay gets
    # dirs from the base layer); language files keep their parent dirs (non-empty).
    find "$DELTA" -type d -empty -delete 2>/dev/null || true
    mkdir -p "$DELTA" # find may have removed the now-empty root on a no-op delta
}

# build_runtime_layer <apko_config> <layer_name> -> sets globals PACK_* via pack_layer.
build_runtime_layer() {
    stage_runtime_delta "$1" "$2"
    pack_layer "$DELTA" "$2"
}

# pin_stage_mtimes <stage_dir> — a layer staged with `install` (bun, rhypedb) carries the
# bake's wall-clock mtimes, and erofs records them per inode (`-T 0 --mkfs-time` doesn't
# override file times), so the SAME binary baked twice got two content addresses. Pin every
# entry to the epoch. apko-built layers already carry deterministic (SOURCE_DATE_EPOCH)
# mtimes and are left alone, so their digests don't move.
pin_stage_mtimes() {
    find "$1" -exec touch -h -d @0 {} +
}

# --- rhypedb runtime layer (the managed-DB engine) ---
# Shared across every project that declares [database]; the DB overlay is rhypedb:base with no
# per-tenant app layer. Contents (paths the agent's DB env points at — keep in step with
# crates/jkbase-agent/src/container_supervisor/managed_db.rs):
#   /opt/rhypedb/bin/rhypedb-server     glibc-dynamic, `onnx-dynamic` (server-side @vectorize)
#   /opt/rhypedb/lib/libonnxruntime.so  ORT_DYLIB_PATH — dlopened on first embed
#   /opt/rhypedb/models/                FASTEMBED_CACHE_DIR — a pinned, offline hf-hub cache
#   /usr/lib/{libstdc++,libssl,libcrypto}.so.*  the closure base lacks (run-rhypedb delta)
# Every byte is under the layer's dm-verity root like any other shared layer, and the ELF
# closure check proves the binary + ORT load on THIS base before anything is packed.
# See docs/managed-rhypedb-design.md §2.8.
bake_rhypedb_layer() {
    stage_runtime_delta "$RHYPEDB_CONFIG" "rhypedb"
    local stage="$DELTA"
    # libstdc++'s gdb pretty-printer script: debugger-only dead weight.
    rm -f "$stage"/usr/lib/libstdc++.so.*-gdb.py
    echo "[rhypedb] staging engine + ONNX Runtime + embedding models under /opt/rhypedb"
    install -Dm0755 "$RHYPEDB_BIN" "$stage/opt/rhypedb/bin/rhypedb-server"
    install -Dm0644 "$RHYPEDB_EMBED_DIR/lib/libonnxruntime.so" "$stage/opt/rhypedb/lib/libonnxruntime.so"
    cp -R "$RHYPEDB_EMBED_DIR/models" "$stage/opt/rhypedb/models"
    find "$stage/opt/rhypedb/models" -type d -exec chmod 0755 {} + -o -type f -exec chmod 0644 {} +
    python3 "$REPO_ROOT/tools/check-elf-closure.py" --root "$stage" --root "$BASE_STAGE" \
        /opt/rhypedb/bin/rhypedb-server /opt/rhypedb/lib/libonnxruntime.so \
        || { echo "[rhypedb] the engine or ONNX Runtime would not load on rhypedb:base — refusing to bake" >&2; exit 1; }
    pin_stage_mtimes "$stage"
    pack_layer "$stage" "rhypedb"
    RHYPEDB_DIGEST="$PACK_DIGEST"; RHYPEDB_FILE="$PACK_FILE"; RHYPEDB_SIZE="$PACK_SIZE"; RHYPEDB_VERITY="$PACK_VERITY"
    RHYPEDB_RH="$PACK_ROOT_HASH"; RHYPEDB_SALT="$PACK_SALT"; RHYPEDB_DS="$PACK_DATA_SIZE"
}

# The platform.json `runtimes.rhypedb` entry for the layer bake_rhypedb_layer just packed.
rhypedb_entry_json() {
    cat <<JSON
{
      "name": "rhypedb", "role": "runtime", "media": "erofs",
      "digest": "$RHYPEDB_DIGEST", "file": "$RHYPEDB_FILE", "size": $RHYPEDB_SIZE, "fs_verity": $RHYPEDB_VERITY,
      "verity": { "root_hash": "$RHYPEDB_RH", "salt": "$RHYPEDB_SALT", "data_size": $RHYPEDB_DS }
    }
JSON
}

# stage_deployed_base — ONLY=rhypedb: extract the base blob the existing platform.json names
# into $BASE_STAGE (unprivileged `fsck.erofs --extract`; the trailing dm-verity tree is ignored
# by erofs), after checking the blob still hashes to its recorded digest.
stage_deployed_base() {
    local base_file base_digest
    read -r base_file base_digest < <(python3 -c 'import json,sys; b=json.load(open(sys.argv[1]))["base"]; print(b["file"], b["digest"])' "$STORE/platform.json")
    [ "sha256:$(sha256sum "$STORE/$base_file" | cut -d' ' -f1)" = "$base_digest" ] \
        || { echo "ONLY=rhypedb: $STORE/$base_file does not hash to platform.json's base digest $base_digest" >&2; exit 1; }
    echo "[base] extracting the deployed base $base_digest"
    BASE_STAGE="$WORK/base-stage"
    rm -rf "$BASE_STAGE"
    fsck.erofs --extract="$BASE_STAGE" --no-preserve "$STORE/$base_file" >/dev/null
}

if [ "$ONLY" = rhypedb ]; then
    stage_deployed_base
    bake_rhypedb_layer
    rhypedb_entry_json > "$WORK/rhypedb-entry.json"
    python3 "$REPO_ROOT/tools/platform-json-swap.py" "$STORE/platform.json" rhypedb "$WORK/rhypedb-entry.json"
    echo "[done] rhypedb $RHYPEDB_DIGEST ($RHYPEDB_SIZE bytes) — engine binary sha256:$(sha256sum "$RHYPEDB_BIN" | cut -d' ' -f1)"
    exit 0
fi

# --- base layer (apko run-base → Wolfi rootfs) ---
stage_base
pack_layer "$BASE_STAGE" "wolfi-base"
BASE_DIGEST="$PACK_DIGEST"; BASE_FILE="$PACK_FILE"; BASE_SIZE="$PACK_SIZE"; BASE_VERITY="$PACK_VERITY"
BASE_RH="$PACK_ROOT_HASH"; BASE_SALT="$PACK_SALT"; BASE_DS="$PACK_DATA_SIZE"

# --- bun runtime layer (just the bun binary) ---
echo "[bun] staging /opt/bun/bin/bun (bun $BUN_VER)"
BUN_STAGE="$WORK/bun-stage"
install -Dm0755 "$BUN_BIN" "$BUN_STAGE/opt/bun/bin/bun"
pin_stage_mtimes "$BUN_STAGE"
pack_layer "$BUN_STAGE" "bun-$BUN_VER"
BUN_DIGEST="$PACK_DIGEST"; BUN_FILE="$PACK_FILE"; BUN_SIZE="$PACK_SIZE"; BUN_VERITY="$PACK_VERITY"
BUN_RH="$PACK_ROOT_HASH"; BUN_SALT="$PACK_SALT"; BUN_DS="$PACK_DATA_SIZE"

# --- node runtime layer (node binary + lib closure, delta'd against base) ---
build_runtime_layer "$NODE_CONFIG" "node"
NODE_DIGEST="$PACK_DIGEST"; NODE_FILE="$PACK_FILE"; NODE_SIZE="$PACK_SIZE"; NODE_VERITY="$PACK_VERITY"
NODE_RH="$PACK_ROOT_HASH"; NODE_SALT="$PACK_SALT"; NODE_DS="$PACK_DATA_SIZE"

# --- rust runtime layer (intentionally near-empty: base already ships libgcc_s.so.1,
#     so the delta drops it; the layer exists only to satisfy the layer plan's
#     per-language runtime lookup — a glibc-dynamic rust binary runs on base alone). ---
build_runtime_layer "$RUST_CONFIG" "rust"
RUST_DIGEST="$PACK_DIGEST"; RUST_FILE="$PACK_FILE"; RUST_SIZE="$PACK_SIZE"; RUST_VERITY="$PACK_VERITY"
RUST_RH="$PACK_ROOT_HASH"; RUST_SALT="$PACK_SALT"; RUST_DS="$PACK_DATA_SIZE"

# --- python runtime layer (CPython interpreter + stdlib closure, delta'd vs base) ---
build_runtime_layer "$PYTHON_CONFIG" "python"
PYTHON_DIGEST="$PACK_DIGEST"; PYTHON_FILE="$PACK_FILE"; PYTHON_SIZE="$PACK_SIZE"; PYTHON_VERITY="$PACK_VERITY"
PYTHON_RH="$PACK_ROOT_HASH"; PYTHON_SALT="$PACK_SALT"; PYTHON_DS="$PACK_DATA_SIZE"

# --- go runtime layer (near-empty: CGO_ENABLED=0 → static binary runs on base alone;
#     the layer exists to satisfy the layer plan's per-language runtime lookup). ---
build_runtime_layer "$GO_CONFIG" "go"
GO_DIGEST="$PACK_DIGEST"; GO_FILE="$PACK_FILE"; GO_SIZE="$PACK_SIZE"; GO_VERITY="$PACK_VERITY"
GO_RH="$PACK_ROOT_HASH"; GO_SALT="$PACK_SALT"; GO_DS="$PACK_DATA_SIZE"

# --- rhypedb runtime layer (see bake_rhypedb_layer) ---
bake_rhypedb_layer

# --- platform manifest (host reads this to inject base + runtime ahead of the app) ---
# `runtimes` is keyed by the server manifest's stamped `runtime` (= the resolved
# build language: bun/node/rust); compute_layer_plan looks the language up here.
cat > "$STORE/platform.json" <<JSON
{
  "schema": 1,
  "base": {
    "name": "wolfi-base", "role": "base", "media": "erofs",
    "digest": "$BASE_DIGEST", "file": "$BASE_FILE", "size": $BASE_SIZE, "fs_verity": $BASE_VERITY,
    "verity": { "root_hash": "$BASE_RH", "salt": "$BASE_SALT", "data_size": $BASE_DS }
  },
  "runtimes": {
    "bun": {
      "name": "bun-$BUN_VER", "role": "runtime", "media": "erofs",
      "digest": "$BUN_DIGEST", "file": "$BUN_FILE", "size": $BUN_SIZE, "fs_verity": $BUN_VERITY,
      "verity": { "root_hash": "$BUN_RH", "salt": "$BUN_SALT", "data_size": $BUN_DS }
    },
    "node": {
      "name": "node", "role": "runtime", "media": "erofs",
      "digest": "$NODE_DIGEST", "file": "$NODE_FILE", "size": $NODE_SIZE, "fs_verity": $NODE_VERITY,
      "verity": { "root_hash": "$NODE_RH", "salt": "$NODE_SALT", "data_size": $NODE_DS }
    },
    "rust": {
      "name": "rust", "role": "runtime", "media": "erofs",
      "digest": "$RUST_DIGEST", "file": "$RUST_FILE", "size": $RUST_SIZE, "fs_verity": $RUST_VERITY,
      "verity": { "root_hash": "$RUST_RH", "salt": "$RUST_SALT", "data_size": $RUST_DS }
    },
    "python": {
      "name": "python", "role": "runtime", "media": "erofs",
      "digest": "$PYTHON_DIGEST", "file": "$PYTHON_FILE", "size": $PYTHON_SIZE, "fs_verity": $PYTHON_VERITY,
      "verity": { "root_hash": "$PYTHON_RH", "salt": "$PYTHON_SALT", "data_size": $PYTHON_DS }
    },
    "go": {
      "name": "go", "role": "runtime", "media": "erofs",
      "digest": "$GO_DIGEST", "file": "$GO_FILE", "size": $GO_SIZE, "fs_verity": $GO_VERITY,
      "verity": { "root_hash": "$GO_RH", "salt": "$GO_SALT", "data_size": $GO_DS }
    },
    "rhypedb": $(rhypedb_entry_json)
  }
}
JSON

echo
echo "[done] layer store: $STORE"
echo "  base         $BASE_DIGEST"
echo "  bun-$BUN_VER $BUN_DIGEST"
echo "  node         $NODE_DIGEST ($NODE_SIZE bytes)"
echo "  rust         $RUST_DIGEST ($RUST_SIZE bytes)"
echo "  python       $PYTHON_DIGEST ($PYTHON_SIZE bytes)"
echo "  go           $GO_DIGEST ($GO_SIZE bytes)"
echo "  rhypedb      $RHYPEDB_DIGEST ($RHYPEDB_SIZE bytes)"
echo "  manifest     $STORE/platform.json"
