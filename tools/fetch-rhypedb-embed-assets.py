#!/usr/bin/env python3
"""Fetch + verify the managed-DB engine's embedding assets (ONNX Runtime + embedding models).

    tools/fetch-rhypedb-embed-assets.py fetch  <out-dir>   # download (only if needed) + verify
    tools/fetch-rhypedb-embed-assets.py verify <out-dir>   # verify only; exit 1 on any drift

Every input is pinned by hash in tools/rhypedb-embed-assets.json. Runs on the BUILD HOST at
asset-install time (tools/install-image-tools.sh RHYPEDB=1); tools/build-base-layer.sh re-verifies
the tree and bakes it into the rhypedb runtime layer, whose dm-verity root then covers every byte.
Nothing here ever runs in, or downloads into, a tenant VM.

<out-dir> layout (what the agent's DB env points the engine at — keep in step with
crates/jkbase-agent/src/container_supervisor/managed_db.rs):

    lib/libonnxruntime.so                                   -> /opt/rhypedb/lib/  (ORT_DYLIB_PATH)
    models/models--<org>--<name>/refs/main                  -> /opt/rhypedb/models/ (FASTEMBED_CACHE_DIR)
    models/models--<org>--<name>/snapshots/<rev>/<file>...

`models/` is a hugging-face hub cache: hf-hub resolves `refs/main` (the pinned revision, no
trailing newline) to `snapshots/<rev>/<file>` and returns a present file WITHOUT any network call,
which is how the engine finds the model offline.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import io
import json
import os
import shutil
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path
from typing import Callable

PINS = Path(__file__).resolve().parent / "rhypedb-embed-assets.json"
ORT_LIB = "lib/libonnxruntime.so"
MODELS = "models"
HF_BASE = "https://huggingface.co"
USER_AGENT = "jkbase-asset-fetch"

Opener = Callable[[str], io.BufferedIOBase]


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def model_dir(repo: str) -> str:
    """hf-hub's cache folder name for a model repo (`Org/name` -> `models--Org--name`)."""
    return f"{MODELS}/models--{repo.replace('/', '--')}"


def expected_tree(pins: dict) -> dict[str, str]:
    """Every file the out-dir must hold (relative path -> sha256), and nothing else."""
    tree = {ORT_LIB: pins["onnxruntime"]["member_sha256"]}
    for m in pins["models"]:
        base, rev = model_dir(m["repo"]), m["revision"]
        tree[f"{base}/refs/main"] = sha256_bytes(rev.encode())
        for name, digest in m["files"].items():
            tree[f"{base}/snapshots/{rev}/{name}"] = digest
    return tree


def verify(root: Path, tree: dict[str, str]) -> list[str]:
    """Problems with `root` against `tree`: missing, mismatched, unexpected or non-regular files."""
    if not root.is_dir():
        return [f"{root}: not a directory"]
    problems = []
    for rel, digest in sorted(tree.items()):
        p = root / rel
        if p.is_symlink() or not p.is_file():
            problems.append(f"{rel}: missing or not a regular file")
        elif sha256_file(p) != digest:
            problems.append(f"{rel}: sha256 mismatch")
    for dirpath, dirnames, filenames in os.walk(root):
        for name in filenames + [d for d in dirnames if Path(dirpath, d).is_symlink()]:
            rel = Path(dirpath, name).relative_to(root).as_posix()
            if rel not in tree:
                problems.append(f"{rel}: unexpected")
    return problems


def default_opener(url: str) -> io.BufferedIOBase:
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    return urllib.request.urlopen(req, timeout=120)  # noqa: S310 (pinned https URLs only)


def download(opener: Opener, url: str, dest: Path, sha256: str, sha512_b64: str | None = None):
    """Stream `url` to `dest`, failing unless it hashes to the pin(s)."""
    if not url.startswith("https://"):
        raise SystemExit(f"[embed] refusing non-https URL {url}")
    dest.parent.mkdir(parents=True, exist_ok=True)
    h256, h512 = hashlib.sha256(), hashlib.sha512()
    with opener(url) as src, open(dest, "wb") as out:
        for chunk in iter(lambda: src.read(1 << 20), b""):
            h256.update(chunk)
            h512.update(chunk)
            out.write(chunk)
    if h256.hexdigest() != sha256:
        raise SystemExit(f"[embed] {url}: sha256 {h256.hexdigest()} != pinned {sha256}")
    if sha512_b64 is not None and base64.b64encode(h512.digest()).decode() != sha512_b64:
        raise SystemExit(f"[embed] {url}: sha512 does not match the registry's published hash")


def write_file(path: Path, data: bytes):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    path.chmod(0o644)


def stage(pins: dict, staging: Path, opener: Opener):
    """Download every pinned input into `staging` in the out-dir layout."""
    ort = pins["onnxruntime"]
    nupkg = staging / ".download" / "onnxruntime.nupkg"
    print(f"[embed] onnxruntime {ort['version']} <- {ort['url']}")
    download(opener, ort["url"], nupkg, ort["sha256"], ort.get("nuget_sha512_base64"))
    with zipfile.ZipFile(nupkg) as z:
        lib = z.read(ort["member"])
    if sha256_bytes(lib) != ort["member_sha256"]:
        raise SystemExit(f"[embed] {ort['member']}: sha256 != pinned member_sha256")
    write_file(staging / ORT_LIB, lib)
    shutil.rmtree(staging / ".download")

    for m in pins["models"]:
        base, rev = staging / model_dir(m["repo"]), m["revision"]
        print(f"[embed] model {m['name']} <- {m['repo']}@{rev}")
        for name, digest in m["files"].items():
            url = f"{HF_BASE}/{m['repo']}/resolve/{rev}/{name}"
            download(opener, url, base / "snapshots" / rev / name, digest)
            (base / "snapshots" / rev / name).chmod(0o644)
        write_file(base / "refs" / "main", rev.encode())  # no newline: hf-hub reads it verbatim


def fetch(out: Path, pins: dict, opener: Opener = default_opener) -> bool:
    """Make `out` hold exactly the pinned tree. Returns True if it downloaded anything."""
    tree = expected_tree(pins)
    if out.exists() and not verify(out, tree):
        print(f"[embed] {out} already holds the pinned assets")
        return False
    out.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=".rhypedb-embed-", dir=out.parent))
    try:
        stage(pins, staging, opener)
        problems = verify(staging, tree)
        if problems:
            raise SystemExit("[embed] staged tree failed verification:\n  " + "\n  ".join(problems))
        for d in [staging, *(p for p in staging.rglob("*") if p.is_dir())]:
            d.chmod(0o755)
        # Swap in whole: `out` is either the old tree or the complete new one, never a mix.
        old = out.with_name(out.name + ".old")
        if old.exists():
            shutil.rmtree(old)
        if out.exists():
            out.rename(old)
        staging.rename(out)
        if old.exists():
            shutil.rmtree(old)
    finally:
        if staging.exists():
            shutil.rmtree(staging)
    print(f"[embed] staged {len(tree)} files into {out}")
    return True


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("action", choices=["fetch", "verify"])
    ap.add_argument("out", type=Path)
    ap.add_argument("--pins", type=Path, default=PINS)
    args = ap.parse_args(argv)
    pins = json.loads(args.pins.read_text())
    if args.action == "fetch":
        fetch(args.out, pins)
        return 0
    problems = verify(args.out, expected_tree(pins))
    for p in problems:
        print(f"[embed] {args.out}: {p}", file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
