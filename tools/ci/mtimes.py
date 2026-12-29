#!/usr/bin/env python3
"""Lets cargo reuse a cached target directory after a fresh checkout.

Cargo rebuilds a crate when a source file is newer than its last build, and a checkout makes every
file new. So the cache carries the content hash of every file it was built from, and a file that is
still the same gets an old time; every other one gets the present.

Usage: mtimes.py save      write the hashes into target/, before the cache is saved
       mtimes.py restore   after the cache is restored
"""

import os
import pathlib
import subprocess
import sys

MANIFEST = pathlib.Path("target/built-from")
OLD = 1_000_000_000  # 2001


def hashes():
    """{path: "<mode> <blob>"} of the checked-out commit."""
    out = subprocess.run(["git", "ls-tree", "-rz", "HEAD"], check=True, capture_output=True, text=True).stdout
    entries = (e.split("\t", 1) for e in out.split("\0") if e)
    return {path: meta for meta, path in entries}


def main(argv):
    now = hashes()
    if argv[1:] == ["save"]:
        MANIFEST.write_text("\0".join(f"{m}\t{p}" for p, m in now.items()), encoding="utf-8")
    elif argv[1:] == ["restore"]:
        if not MANIFEST.exists():
            print("no cached build")
            return
        entries = (e.split("\t", 1) for e in MANIFEST.read_text(encoding="utf-8").split("\0"))
        built = {path: meta for meta, path in entries}
        same = 0
        for path, meta in now.items():
            if os.path.islink(path) or not os.path.isfile(path):
                continue
            unchanged = built.get(path) == meta
            same += unchanged
            os.utime(path, (OLD, OLD) if unchanged else None)
        print(f"{same} of {len(now)} files as in the cached build")
    else:
        sys.exit("usage: mtimes.py save | mtimes.py restore")


if __name__ == "__main__":
    main(sys.argv)
