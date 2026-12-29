#!/usr/bin/env python3
"""prune.py aside|back: keeps what no pull request can use out of the build a landing run saves (action
`rust-save`). `aside` moves it out of `target` before the save, `back` returns it for the tests that follow.

That is the programs of the integration tests (`tests/*.rs`) and the examples: every one carries a whole
copy of what it links, together about a quarter of the kept build, which each job of each PR fetches and unpacks. A PR
builds them only for the crates it changes, so anew in any case. Cargo builds one that is missing again, from
the libraries that are kept: that is some linking in the next landing run, which nobody waits for.

`aside` also deletes all but the newest of the states the compiler keeps for its next run.
"""

import json
import pathlib
import shutil
import subprocess
import sys


def unused(metadata, names):
    """Those of the file `names` in target/debug/deps that are an integration test's or an example's program."""
    kinds = {}
    for package in metadata["packages"]:
        for target in package["targets"]:
            kinds.setdefault(target["name"].replace("-", "_"), set()).add(target["kind"][0])
    only = {name for name, kind in kinds.items() if kind <= {"test", "example", "bench"}}
    return [n for n in names if "." not in n and n.rpartition("-")[0] in only]


def older_sessions(crate):
    """All but the newest of the states rustc keeps in `crate`, a folder of target/debug/incremental.

    It keeps the one before too, but reads only the newest: up to twice the state for every job to unpack.
    A state is a folder `s-<time in base 36>-<random>-<hash>`.
    """
    sessions = [p for p in crate.glob("s-*-*-*") if p.is_dir() and not p.name.endswith("-working")]
    return sorted(sessions, key=lambda p: int(p.name.split("-")[1], 36))[:-1]


def main(direction):
    metadata = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"], check=True, capture_output=True, text=True
        ).stdout
    )
    target = pathlib.Path(metadata["target_directory"])
    # Beside `target`, so that a move is a rename: file times stay, and cargo finds everything as it was.
    aside = target.with_name(target.name + "-aside")
    if direction == "back":
        for p in [p for p in aside.rglob("*") if p.is_file()]:
            p.rename(target / p.relative_to(aside))
        return
    debug = target / "debug"
    deps = debug / "deps"
    gone = [deps / n for n in unused(metadata, [p.name for p in deps.iterdir()])]
    gone += [p for p in debug.glob("examples/*") if p.is_file() and "." not in p.name]
    size = sum(p.stat().st_size for p in gone)
    for p in gone:
        to = aside / p.relative_to(target)
        to.parent.mkdir(parents=True, exist_ok=True)
        p.rename(to)
    old = [s for crate in debug.glob("incremental/*") for s in older_sessions(crate)]
    for s in old:
        shutil.rmtree(s)
        s.with_name(s.name.rpartition("-")[0] + ".lock").unlink(missing_ok=True)
    print(f"{len(old)} older compiler states deleted")
    print(f"{len(gone)} programs of integration tests and examples kept out, {size >> 20} MB")


if __name__ == "__main__":
    main(sys.argv[1])
