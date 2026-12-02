#!/usr/bin/env bash
# Install the pinned image-build tooling for WS2 (apko) + stage the baked Bun
# binary. No Go required — apko/melange ship prebuilt static linux/amd64 binaries.
# Run once on a build/CI host with network egress to GitHub + bun.sh.
#
# Usage: tools/install-image-tools.sh   (override versions/paths via env)
set -euo pipefail

APKO_VER="${APKO_VER:-1.2.16}"
MELANGE_VER="${MELANGE_VER:-0.52.1}" # only needed if/when we package a jkbuild apk
BUN_VER="${BUN_VER:-1.3.14}"         # standard x64 (AVX2). No FC CPU template is used, so the guest has host AVX2;
TRUNK_VER="${TRUNK_VER:-0.21.14}"    # the trunk CLI, staged for the build-trunk toolchain (TRUNK=1)
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"
ASSET_DIR="${ASSET_DIR:-$REPO_ROOT/.firecracker/assets}"

mkdir -p "$BIN_DIR" "$ASSET_DIR"

fetch_tool() { # name version url-template
    local name="$1" ver="$2" url="$3"
    if command -v "$name" >/dev/null 2>&1; then
        echo "[install] $name already on PATH ($(command -v "$name"))"
        return
    fi
    echo "[install] $name $ver -> $BIN_DIR"
    local tgz
    tgz="$(mktemp -d)/$name.tar.gz"
    curl -fSL -o "$tgz" "$url"
    tar -xzf "$tgz" -C "$(dirname "$tgz")"
    # chainguard tarballs contain the binary named like `${name}_${ver}_linux_amd64`.
    local found
    found="$(find "$(dirname "$tgz")" -type f -name "${name}*linux_amd64" ! -name '*.tar.gz' | head -1)"
    [ -n "$found" ] || found="$(find "$(dirname "$tgz")" -type f -name "$name" | head -1)"
    install -m755 "$found" "$BIN_DIR/$name"
    echo "[install] $("$BIN_DIR/$name" version 2>/dev/null | head -1 || echo "$name installed")"
}

fetch_tool apko "$APKO_VER" \
    "https://github.com/chainguard-dev/apko/releases/download/v${APKO_VER}/apko_${APKO_VER}_linux_amd64.tar.gz"

# melange is optional for v1 (we inject bun + jkbuild-init in build-image.sh
# rather than packaging an apk). Install it only when MELANGE=1.
if [ "${MELANGE:-0}" = "1" ]; then
    fetch_tool melange "$MELANGE_VER" \
        "https://github.com/chainguard-dev/melange/releases/download/v${MELANGE_VER}/melange_${MELANGE_VER}_linux_amd64.tar.gz"
fi

# Baked Bun binary (standard x64/AVX2). NB the solid-refresh/Vite build failure is
# NOT an AVX2/baseline issue (standard bun reproduces it) — it's a bun *runtime*
# resolver bug; the fix is real `nodejs` in the build toolchain (build-bun.apko.yaml),
# which `bun run build` delegates Vite to via its node shebang. See that file's note.
bun_zip="$(mktemp -d)/bun.zip"
echo "[install] bun $BUN_VER (standard) -> $ASSET_DIR/bun"
curl -fSL -o "$bun_zip" \
    "https://github.com/oven-sh/bun/releases/download/bun-v${BUN_VER}/bun-linux-x64.zip"
if [ -n "${BUN_SHA256:-}" ]; then
    echo "${BUN_SHA256}  $bun_zip" | sha256sum -c - || {
        echo "[install] bun sha256 mismatch" >&2
        exit 1
    }
fi
unzip -o -j "$bun_zip" -d "$ASSET_DIR" '*/bun' >/dev/null
chmod 0755 "$ASSET_DIR/bun"
echo "[install] bun staged: $("$ASSET_DIR/bun" --version 2>/dev/null || echo '(version check needs glibc match)')"

# Baked trunk CLI (x64), for the build-trunk static toolchain. Gated behind TRUNK=1
# so the default install (bun/node/rust/etc.) doesn't always pull it. The release
# tarball is `trunk-x86_64-unknown-linux-gnu.tar.gz` containing a single `trunk`
# binary. The toolchain ALSO needs the wasm32-unknown-unknown Rust std baked by
# build-image.sh (INJECT_TRUNK) — run `rustup target add wasm32-unknown-unknown`.
if [ "${TRUNK:-0}" = "1" ]; then
    trunk_tgz="$(mktemp -d)/trunk.tar.gz"
    echo "[install] trunk $TRUNK_VER -> $ASSET_DIR/trunk"
    curl -fSL -o "$trunk_tgz" \
        "https://github.com/trunk-rs/trunk/releases/download/v${TRUNK_VER}/trunk-x86_64-unknown-linux-gnu.tar.gz"
    if [ -n "${TRUNK_SHA256:-}" ]; then
        echo "${TRUNK_SHA256}  $trunk_tgz" | sha256sum -c - || {
            echo "[install] trunk sha256 mismatch" >&2
            exit 1
        }
    fi
    tar -xzf "$trunk_tgz" -C "$(dirname "$trunk_tgz")"
    install -m755 "$(find "$(dirname "$trunk_tgz")" -type f -name trunk | head -1)" "$ASSET_DIR/trunk"
    echo "[install] trunk staged: $("$ASSET_DIR/trunk" --version 2>/dev/null || echo '(version check needs glibc match)')"
fi

# Baked rhypedb-server (the managed-DB engine), for the `rhypedb` runtime base layer.
# Gated behind RHYPEDB=1 so the default install doesn't require the rhypedb checkout.
# Unlike bun/trunk (release tarballs), rhypedb-server is built locally from the sibling
# rhypedb repo (RHYPEDB_SRC) for x86_64-unknown-linux-gnu with ONLY the `onnx-dynamic`
# feature: server-side `@vectorize` embeddings, with ONNX Runtime dlopened at first use
# (ORT_DYLIB_PATH) rather than linked or downloaded at build time. ORT and the embedding
# model come from tools/fetch-rhypedb-embed-assets.py (hash-pinned in
# tools/rhypedb-embed-assets.json) into $ASSET_DIR/rhypedb-embed. glibc-dynamic, because ORT
# is a glibc C++ library: the binary's closure (libssl/libcrypto/libstdc++ over base's glibc)
# ships in the layer via images/apko/run-rhypedb.apko.yaml, and the bake's ELF-closure check
# refuses a binary that links a newer glibc than base provides. Needs the OpenSSL headers
# (libssl-dev) on the build host. The bake (build-base-layer.sh) stages all of it into the
# rhypedb layer. See docs/managed-rhypedb-design.md §2.8.
if [ "${RHYPEDB:-0}" = "1" ]; then
    RHYPEDB_SRC="${RHYPEDB_SRC:-$REPO_ROOT/../rhypedb}"
    [ -d "$RHYPEDB_SRC" ] || {
        echo "[install] rhypedb source not found at $RHYPEDB_SRC" >&2
        echo "[install]   The managed-DB runtime layer is baked from a sibling rhypedb checkout." >&2
        echo "[install]   Clone it next to jkbase, or set RHYPEDB_SRC=/path/to/rhypedb." >&2
        echo "[install]   (tools/dev asks for it via RHYPEDB=1; baselayers requires the result.)" >&2
        exit 1
    }
    command -v cargo >/dev/null || { echo "[install] cargo required to build rhypedb-server" >&2; exit 1; }
    echo "[install] building rhypedb-server (glibc, --features onnx-dynamic) from $RHYPEDB_SRC"
    (
        cd "$RHYPEDB_SRC"
        # Add the gnu target for the toolchain that will ACTUALLY do this build. rhypedb pins its
        # own toolchain (or none, falling back to the default) — NOT jkbase's rust-toolchain.toml,
        # which stops applying the moment we leave the jkbase tree. Running `rustup target add`
        # before the `cd` added it to jkbase's pinned toolchain, where it was already present, so
        # the build then failed with "can't find crate for `std`" while `tools/dev preflight`
        # cheerfully reported the musl target ✓ (it checks the pinned one too). The explicit
        # --target keeps the output path fixed whatever the toolchain's host triple says.
        rustup target add x86_64-unknown-linux-gnu >/dev/null 2>&1 || true
        cargo build -p rhypedb-server --release --no-default-features --features onnx-dynamic \
            --target x86_64-unknown-linux-gnu
    )
    install -m755 "$RHYPEDB_SRC/target/x86_64-unknown-linux-gnu/release/rhypedb-server" \
        "$ASSET_DIR/rhypedb-server"
    echo "[install] rhypedb-server staged: $("$ASSET_DIR/rhypedb-server" --version 2>/dev/null | head -1 || echo '(staged)')"
    python3 "$REPO_ROOT/tools/fetch-rhypedb-embed-assets.py" fetch "$ASSET_DIR/rhypedb-embed"
fi

# Host layer tooling for tools/build-base-layer.sh (WS4): mkfs.erofs packs the
# shared base/runtime erofs layers; fsverity is best-effort defense-in-depth on
# the host blobs. These are OS packages, not Chainguard tarballs.
if ! command -v mkfs.erofs >/dev/null 2>&1 || ! command -v fsverity >/dev/null 2>&1; then
    if command -v apt-get >/dev/null 2>&1; then
        echo "[install] erofs-utils + fsverity (host layer tooling) via apt"
        sudo apt-get install -y -q erofs-utils fsverity || \
            echo "[install] WARNING: could not install erofs-utils/fsverity; build-base-layer.sh needs mkfs.erofs" >&2
    else
        echo "[install] NOTE: install erofs-utils (mkfs.erofs) + fsverity for tools/build-base-layer.sh" >&2
    fi
fi

echo "[install] done. apko=$BIN_DIR/apko bun=$ASSET_DIR/bun mkfs.erofs=$(command -v mkfs.erofs || echo MISSING)"
echo "[install] ensure $BIN_DIR is on PATH, then run tools/build-image.sh + tools/build-base-layer.sh"
