#!/usr/bin/env bash
# Build the shared, content-addressed runtime LAYERS for the layered runtime (WS2/WS4):
#   - base       : minimal Wolfi glibc rootfs from images/apko/run-base.apko.yaml,
#                  shared by every app/language (Bun's binary is NOT here).
#   - bun runtime: just /opt/bun/bin/bun, shared across all apps on a given Bun
#                  version (so a Bun bump never re-ships per deploy — dedup holds).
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
# Host tooling (NOT in the VM): apko + erofs-utils (mkfs.erofs) + fsverity-utils.
#   tools/install-image-tools.sh installs them.
#
# Usage: tools/build-base-layer.sh   (override via env: STORE, BASE_CONFIG, BUN_BIN, BUN_VER)
#
# ONLY=rhypedb tools/build-base-layer.sh — re-bake JUST the managed-DB engine layer from
# $RHYPEDB_BIN and swap ONLY `runtimes.rhypedb` in the EXISTING platform.json. A rhypedb
# upgrade must not re-run apko: a full bake drifts every base/runtime digest, and a store
# carrying that drift re-plans every tenant onto new blobs. The old engine blob is left in
# the store (deployed metadata images pin it by name until they redeploy; the host's boot
# GC reaps it once nothing does). tools/ship-rhypedb-layer.sh ships the result to a host.
#
# ONLY=stalwart tools/build-base-layer.sh — the same for the managed-mailbox server's layer,
# `runtimes.stalwart`, from $STALWART_BUILD as tools/stalwart/build.sh leaves it. A full bake
# keeps the store's entry as it is: the server takes a build of its own (docs/mail-layer.md).
#
# ROOTLESS=1, with ONLY=... — bake without sudo. Those stages are all the caller's own files, so the
# blob is the same; only fs-verity on this store's copy is left out (`fs_verity: false`).
set -euo pipefail
ONLY="${ONLY:-}"
ROOTLESS="${ROOTLESS:-}"
[ "$ROOTLESS" != 0 ] || ROOTLESS=
if [ -n "$ROOTLESS" ] && [ -z "$ONLY" ]; then
    echo "ROOTLESS needs ONLY: the base has files that only root can read" >&2
    exit 1
fi
case "$ONLY" in ""|rhypedb|stalwart) ;; *) echo "ONLY must be empty, 'rhypedb' or 'stalwart' (got '$ONLY')" >&2; exit 1 ;; esac

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BASE_CONFIG="${BASE_CONFIG:-$REPO_ROOT/images/apko/run-base.apko.yaml}"
NODE_CONFIG="${NODE_CONFIG:-$REPO_ROOT/images/apko/run-node.apko.yaml}"
RUST_CONFIG="${RUST_CONFIG:-$REPO_ROOT/images/apko/run-rust.apko.yaml}"
PYTHON_CONFIG="${PYTHON_CONFIG:-$REPO_ROOT/images/apko/run-python.apko.yaml}"
GO_CONFIG="${GO_CONFIG:-$REPO_ROOT/images/apko/run-go.apko.yaml}"
STORE="${STORE:-$REPO_ROOT/.firecracker/baselayers}"
BUN_BIN="${BUN_BIN:-$REPO_ROOT/.firecracker/assets/bun}"
BUN_VER="${BUN_VER:-1.3.14}"
# The managed-DB (RhypeDB) server binary: a musl-static, ONNX-off build of
# rhypedb-server staged by tools/install-image-tools.sh (RHYPEDB=1). See
# docs/managed-rhypedb-design.md.
RHYPEDB_BIN="${RHYPEDB_BIN:-$REPO_ROOT/.firecracker/assets/rhypedb-server}"
# The engine's release version, recorded as `runtimes.rhypedb.engine_version` so
# ship-rhypedb-layer.sh can tell an engine downgrade from an upgrade (the binary has no
# --version). RHYPEDB_VERSION wins; otherwise the `<version> <sha256>` sidecar
# install-image-tools.sh writes at $RHYPEDB_BIN.version, used only while its hash still
# matches the binary. Neither ⇒ the field is left out and the ship guard treats the engine as
# unknown (fail closed).
RHYPEDB_VERSION="${RHYPEDB_VERSION:-}"
STALWART_BUILD="${STALWART_BUILD:-$REPO_ROOT/.firecracker/assets/stalwart}"
WORK="${WORK:-$REPO_ROOT/.firecracker/work/base-layer}"
export PATH="$HOME/.local/bin:$PATH"

command -v mkfs.erofs >/dev/null || { echo "mkfs.erofs not found — apt-get install erofs-utils" >&2; exit 1; }
command -v veritysetup >/dev/null || { echo "veritysetup not found — apt-get install cryptsetup-bin (dm-verity hash tree)" >&2; exit 1; }
[ "$ONLY" = stalwart ] || [ -f "$RHYPEDB_BIN" ] || { echo "rhypedb-server binary missing at $RHYPEDB_BIN — run RHYPEDB=1 tools/install-image-tools.sh" >&2; exit 1; }
if [ -n "$ONLY" ]; then
    [ -f "$STORE/platform.json" ] || { echo "ONLY=$ONLY swaps one entry of an existing $STORE/platform.json — none found (run a full bake first)" >&2; exit 1; }
else
command -v apko >/dev/null || { echo "apko not found — run tools/install-image-tools.sh" >&2; exit 1; }
command -v rsync >/dev/null || { echo "rsync not found — apt-get install rsync (runtime-layer delta)" >&2; exit 1; }
[ -f "$BUN_BIN" ] || { echo "bun binary missing at $BUN_BIN — run tools/install-image-tools.sh" >&2; exit 1; }

# The delta + overlay scheme's load-bearing assumption: base and every per-language
# runtime closure must link the SAME glibc/ld-linux/libgcc. Base's libs are what is
# actually present at runtime (the runtimes' identical copies are delta'd out), so a
# runtime lockfile that drifted to a newer ABI would link symbols base can't satisfy.
# The four lockfiles are regenerated independently, so assert they agree before baking.
python3 - "${BASE_CONFIG%.yaml}.lock.json" "${NODE_CONFIG%.yaml}.lock.json" "${RUST_CONFIG%.yaml}.lock.json" "${PYTHON_CONFIG%.yaml}.lock.json" "${GO_CONFIG%.yaml}.lock.json" <<'PY' || { echo "[lib-check] runtime lockfiles disagree with base on glibc/ld-linux/libgcc — regenerate all run-*.apko.lock.json together" >&2; exit 1; }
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
for name, path in (("node", sys.argv[2]), ("rust", sys.argv[3]), ("python", sys.argv[4]), ("go", sys.argv[5])):
    rv = vers(path) or {}
    for lib, v in rv.items():
        if lib in base and base[lib] != v:
            print(f"[lib-check] MISMATCH {lib}: base={base[lib]} {name}={v}", file=sys.stderr)
            bad = True
sys.exit(1 if bad else 0)
PY
fi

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
    # reproducible, content-stable blob. Run as root, unless ROOTLESS: the trusted base preserves Wolfi's
    # intended perms (some dirs are non-readable to a non-owner), which root can still read.
    local mkfs=(mkfs.erofs -zlz4hc --all-root -T 0 --mkfs-time -U "$uuid" "$tmp" "$stage")
    if [ -n "$ROOTLESS" ]; then
        # As sudo does: with it set, the hash would be another.
        env -u SOURCE_DATE_EPOCH "${mkfs[@]}" >/dev/null
    else
        sudo "${mkfs[@]}" >/dev/null
        sudo chown "$(id -u):$(id -g)" "$tmp"
    fi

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
    if [ -z "$ROOTLESS" ] && sudo fsverity enable "$STORE/$PACK_FILE" >/dev/null 2>&1; then
        PACK_VERITY=true
    else
        PACK_VERITY=false
    fi
    echo "[layer] $name -> $PACK_FILE ($PACK_SIZE bytes, fs-verity=$PACK_VERITY, dm-verity root=${PACK_ROOT_HASH:0:16}… data_size=$PACK_DATA_SIZE)"
}

# build_runtime_layer <apko_config> <layer_name> -> sets globals PACK_* via pack_layer.
# Builds the apko rootfs for a per-language runtime, DELTAs it against the shared
# base stage ($BASE_STAGE, set during the base build below) so only files NOT
# byte-identical to base survive (glibc &c. come from the base layer at overlay
# time, not re-shipped), and packs the delta as a content-addressed erofs blob.
build_runtime_layer() {
    local config="$1" name="$2"
    echo "[$name] apko build $config"
    local lock="${config%.yaml}.lock.json"
    local lock_arg=()
    [ -f "$lock" ] && lock_arg=(--lockfile "$lock")
    local oci="$WORK/$name-oci.tar"
    apko build "$config" "jkbase-$name:latest" "$oci" --arch x86_64 "${lock_arg[@]}" >/dev/null
    local full="$WORK/$name-full"
    rm -rf "$full"; mkdir -p "$full"
    local oci_layers
    oci_layers="$(tar xf "$oci" -O manifest.json |
        python3 -c 'import json,sys; print("\n".join(json.load(sys.stdin)[0]["Layers"]))')"
    for layer in $oci_layers; do
        tar xf "$oci" -O "$layer" |
            tar xz -C "$full" --no-same-owner --exclude='dev/*' --exclude='./dev/*'
    done
    # Delta against the shared base: rsync skips any file byte-identical to the one
    # under $BASE_STAGE, leaving only this runtime's additions (node + its libs; or
    # just libgcc_s.so.1 for rust). Keeps the base's glibc unduplicated.
    local delta="$WORK/$name-delta"
    rm -rf "$delta"; mkdir -p "$delta"
    rsync -a --compare-dest="$BASE_STAGE/" "$full/" "$delta/"
    # The delta is this language's ADDITIONS over base. Strip files that base owns or
    # that are build-only metadata, so the runtime layer never SHADOWS base with a
    # stale/regressed copy and never ships dead weight:
    #   - system identity (passwd/group/shadow): base declares the `app` account; a
    #     runtime image without it would otherwise shadow base and drop that user.
    #   - ld.so.cache: base's is the authoritative superset; ld.so path-search still
    #     finds THIS layer's own libs, so a smaller per-runtime cache only regresses.
    #   - apk db / sbom / apko metadata: build provenance, useless at runtime.
    #   - C/C++ dev headers: build-time only (nodejs-minimal still bundles them).
    rm -rf "$delta"/etc/passwd "$delta"/etc/group "$delta"/etc/shadow \
           "$delta"/etc/ld.so.cache "$delta"/etc/apko.json "$delta"/etc/apk \
           "$delta"/lib/apk "$delta"/usr/lib/apk "$delta"/var/lib/db/sbom \
           "$delta"/usr/include 2>/dev/null || true
    # Prune the empty directory skeleton rsync/strip leave behind (the overlay gets
    # dirs from the base layer); language files keep their parent dirs (non-empty).
    find "$delta" -type d -empty -delete 2>/dev/null || true
    mkdir -p "$delta" # find may have removed the now-empty root on a no-op delta
    pack_layer "$delta" "$name"
}

# pin_stage_mtimes <stage_dir> — a layer staged with `install` (bun, rhypedb) carries the
# bake's wall-clock mtimes, and erofs records them per inode (`-T 0 --mkfs-time` doesn't
# override file times), so the SAME binary baked twice got two content addresses. Pin every
# entry to the epoch. apko-built layers already carry deterministic (SOURCE_DATE_EPOCH)
# mtimes and are left alone, so their digests don't move.
pin_stage_mtimes() {
    find "$1" -exec touch -h -d @0 {} +
}

# --- rhypedb runtime layer (the managed-DB server binary) ---
# A single musl-static rhypedb-server staged at /opt/rhypedb/bin/rhypedb-server, shared
# across every project that declares [database]. Like the rust/go layers it carries no
# libc closure (statically linked → runs on base alone); the layer exists to satisfy
# compute_layer_plan's per-language runtime lookup (key "rhypedb"). The DB overlay is
# rhypedb:base with no per-tenant app layer. See docs/managed-rhypedb-design.md.
bake_rhypedb_layer() {
    echo "[rhypedb] staging /opt/rhypedb/bin/rhypedb-server"
    local stage="$WORK/rhypedb-stage"
    install -Dm0755 "$RHYPEDB_BIN" "$stage/opt/rhypedb/bin/rhypedb-server"
    pin_stage_mtimes "$stage"
    pack_layer "$stage" "rhypedb"
    RHYPEDB_DIGEST="$PACK_DIGEST"; RHYPEDB_FILE="$PACK_FILE"; RHYPEDB_SIZE="$PACK_SIZE"; RHYPEDB_VERITY="$PACK_VERITY"
    RHYPEDB_RH="$PACK_ROOT_HASH"; RHYPEDB_SALT="$PACK_SALT"; RHYPEDB_DS="$PACK_DATA_SIZE"
    rhypedb_engine_version
}

# Sets RHYPEDB_VERSION (see its definition) or leaves it empty with a warning.
rhypedb_engine_version() {
    if [ -z "$RHYPEDB_VERSION" ] && [ -f "$RHYPEDB_BIN.version" ]; then
        local ver sha
        read -r ver sha < "$RHYPEDB_BIN.version"
        if [ "$sha" = "$(sha256sum "$RHYPEDB_BIN" | cut -d' ' -f1)" ]; then
            RHYPEDB_VERSION="$ver"
        else
            echo "[rhypedb] WARNING: $RHYPEDB_BIN.version describes another binary — ignoring it" >&2
        fi
    fi
    if [ -n "$RHYPEDB_VERSION" ]; then
        [[ "$RHYPEDB_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$ ]] \
            || { echo "RHYPEDB_VERSION '$RHYPEDB_VERSION' is not a semver" >&2; exit 1; }
        echo "[rhypedb] engine version $RHYPEDB_VERSION"
    else
        echo "[rhypedb] WARNING: engine version unknown (set RHYPEDB_VERSION); ship-rhypedb-layer.sh will treat it as a possible downgrade" >&2
    fi
}

# The platform.json `runtimes.rhypedb` entry for the layer bake_rhypedb_layer just packed.
rhypedb_entry_json() {
    local ver=""
    [ -n "$RHYPEDB_VERSION" ] && ver=", \"engine_version\": \"$RHYPEDB_VERSION\""
    cat <<JSON
{
      "name": "rhypedb", "role": "runtime", "media": "erofs",
      "digest": "$RHYPEDB_DIGEST", "file": "$RHYPEDB_FILE", "size": $RHYPEDB_SIZE, "fs_verity": $RHYPEDB_VERITY,
      "verity": { "root_hash": "$RHYPEDB_RH", "salt": "$RHYPEDB_SALT", "data_size": $RHYPEDB_DS }$ver
    }
JSON
}

# --- stalwart runtime layer (the managed-mailbox server, its settings and spam rules) ---
# All of /opt/stalwart, laid out by tools/stalwart/stage.sh. The server is static, so like the
# rhypedb one it runs on base alone. The entry names the source it was built from, which the host
# offers to its users (docs/managed-mailboxes-design.md §8.4).
bake_stalwart_layer() {
    local stage="$WORK/stalwart-stage"
    echo "[stalwart] staging /opt/stalwart"
    "$REPO_ROOT/tools/stalwart/stage.sh" "$STALWART_BUILD" "$stage/opt/stalwart"
    pin_stage_mtimes "$stage"
    pack_layer "$stage" "stalwart"
    python3 - "$stage/opt/stalwart/build.json" "$WORK/stalwart-entry.json" \
        "$PACK_DIGEST" "$PACK_FILE" "$PACK_SIZE" "$PACK_VERITY" "$PACK_ROOT_HASH" "$PACK_SALT" "$PACK_DATA_SIZE" <<'PY'
import json, sys
build, out, digest, file, size, fs_verity, root, salt, data_size = sys.argv[1:]
b = json.load(open(build))
json.dump({
    "name": "stalwart", "role": "runtime", "media": "erofs",
    "digest": digest, "file": file, "size": int(size), "fs_verity": fs_verity == "true",
    "verity": {"root_hash": root, "salt": salt, "data_size": int(data_size)},
    "engine_version": b["version"], "source_commit": b["commit"], "source_sha256": b["source_sha256"],
}, open(out, "w"), indent=2)
PY
}

if [ "$ONLY" = stalwart ]; then
    bake_stalwart_layer
    python3 "$REPO_ROOT/tools/platform-json-swap.py" "$STORE/platform.json" stalwart "$WORK/stalwart-entry.json"
    echo "[done] stalwart $PACK_DIGEST ($PACK_SIZE bytes)"
    exit 0
fi

if [ "$ONLY" = rhypedb ]; then
    bake_rhypedb_layer
    rhypedb_entry_json > "$WORK/rhypedb-entry.json"
    python3 "$REPO_ROOT/tools/platform-json-swap.py" "$STORE/platform.json" rhypedb "$WORK/rhypedb-entry.json"
    echo "[done] rhypedb $RHYPEDB_DIGEST ($RHYPEDB_SIZE bytes) — engine binary sha256:$(sha256sum "$RHYPEDB_BIN" | cut -d' ' -f1)"
    exit 0
fi

# --- base layer (apko run-base → Wolfi rootfs) ---
echo "[base] apko build $BASE_CONFIG"
# Reproducible package set via the committed lockfile when present (rolling Wolfi
# repo otherwise drifts the base-layer digest run to run). Regenerate with:
#   apko lock "$BASE_CONFIG" --arch x86_64 --output "${BASE_CONFIG%.yaml}.lock.json"
BASE_LOCK="${BASE_CONFIG%.yaml}.lock.json"
base_lock_arg=()
[ -f "$BASE_LOCK" ] && base_lock_arg=(--lockfile "$BASE_LOCK")
apko build "$BASE_CONFIG" jkbase-run-base:latest "$WORK/base-oci.tar" --arch x86_64 "${base_lock_arg[@]}" >/dev/null
BASE_STAGE="$WORK/base-stage"
mkdir -p "$BASE_STAGE"
# docker-archive: apply the ordered layer tarballs (skip device nodes — non-root).
base_layers="$(tar xf "$WORK/base-oci.tar" -O manifest.json |
    python3 -c 'import json,sys; print("\n".join(json.load(sys.stdin)[0]["Layers"]))')"
for layer in $base_layers; do
    tar xf "$WORK/base-oci.tar" -O "$layer" |
        tar xz -C "$BASE_STAGE" --no-same-owner --exclude='dev/*' --exclude='./dev/*'
done
# Mountpoints the layered runtime composes/pivots into (overlay needs the dirs to
# exist in some layer; the base is the right home for the FHS skeleton + /app + /opt).
mkdir -p "$BASE_STAGE"/{proc,sys,dev,tmp,run,var,etc,app,opt}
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

# The mail layer isn't baked here (see ONLY=stalwart): its entry is carried over.
STALWART_KEPT=""
if [ -f "$STORE/platform.json" ]; then
    STALWART_KEPT="$(python3 - "$STORE/platform.json" <<'PY'
import json, sys
entry = json.load(open(sys.argv[1])).get("runtimes", {}).get("stalwart")
if entry:
    print(',\n    "stalwart": ' + json.dumps(entry))
PY
)"
fi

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
    "rhypedb": $(rhypedb_entry_json)$STALWART_KEPT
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
