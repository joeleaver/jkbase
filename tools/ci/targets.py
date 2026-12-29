#!/usr/bin/env python3
"""Which test programs a PR builds: those of the crates it tests, not the whole workspace's.

Usage: targets.py [<package>...]   prints cargo's target flags for `--workspace`; none for no package,
                                   which means every target of every crate.

A PR that changes a crate below the server would otherwise compile the server's test program, by far the
longest, and then run none of its tests. `-p` can't do this: it gives the dependencies other features than
the kept build has. These flags leave the features alone, but cargo takes them for the whole workspace:
`--lib` builds every library's tests, and a `--test` name shared by two crates builds both. That is only
work, never a wrong run: which tests run is up to nextest's filter. The long ones are programs, not
libraries. Every `cargo nextest` call of a job needs the same flags, or it builds the rest after all.
"""

import json
import subprocess
import sys

FLAGS = {"bin": "--bin", "test": "--test", "example": "--example", "bench": "--bench"}


def flags(metadata, packages):
    """The flags for every target of `packages` that holds tests, as cargo itself lists them."""
    if not packages:
        return []
    found = {p["name"]: p["targets"] for p in metadata["packages"]}
    out = set()
    for package in packages:
        if package not in found:
            sys.exit(f"no crate {package} in the workspace")
        for target in found[package]:
            kind = target["kind"][0]
            if target["test"]:
                out.add((FLAGS[kind], target["name"]) if kind in FLAGS else ("--lib",))
    if not out:
        sys.exit(f"no target with tests in {' '.join(packages)}")
    return [word for flag in sorted(out) for word in flag]


def main(packages):
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"], check=True, capture_output=True, text=True
        ).stdout
    )
    print(" ".join(flags(metadata, packages)))


if __name__ == "__main__":
    main(sys.argv[1:])
