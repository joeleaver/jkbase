#!/usr/bin/env python3
"""CHANGES.md of a source archive: every file that isn't as upstream's `base` has it, with the day
of its last change (AGPL section 5).

  source-changes.py <checkout> <base> <commit> <source-dir>

Compares the files themselves, so that what the packing cuts out of one counts too.
"""
import os
import subprocess
import sys

# Gets the libraries' section only after this.
LATER = {".cargo/config.toml"}


def main():
    repo, base, commit, source = sys.argv[1:]

    def git(*args, **kw):
        run = ["git", "-C", repo, "-c", "core.quotePath=false", *args]
        env = {**os.environ, "TZ": "UTC"}
        return subprocess.run(run, check=True, capture_output=True, text=True, env=env, **kw).stdout

    def blobs(tree):
        rows = (row.split("\t", 1) for row in git("ls-tree", "-rz", tree).split("\0") if row)
        return {name: about.split()[2] for about, name in rows}

    names = []
    for folder, _, found in os.walk(source):
        names += [os.path.relpath(os.path.join(folder, f), source) for f in found]
    names.sort()
    paths = "".join(os.path.join(os.path.realpath(source), n) + "\n" for n in names)
    now = dict(zip(names, git("hash-object", "--no-filters", "--stdin-paths", input=paths).split()))

    dates = ["--date=format-local:%Y-%m-%d", "--format=@%cd"]
    changed, day = {}, None
    for line in git("log", "--no-merges", "--name-only", *dates, f"{base}..{commit}").splitlines():
        if line.startswith("@"):
            day = line[1:]
        elif line:
            changed.setdefault(line, day)
    packed = git("show", "-s", *dates, commit).strip()[1:]
    before, ours = blobs(base), blobs(commit)

    print(f"""# Changed files

Changed or added since Stalwart {base}, with the day of the last change (UTC). For a file out of which
parts under Stalwart's enterprise licence were cut, and for one made for this archive, that is the day
of this version. Files that were taken out whole aren't listed; README.md says which kinds.
""")
    for name in names:
        if now[name] == before.get(name) and name not in LATER:
            continue
        as_committed = now[name] == ours.get(name) and name not in LATER
        print(f"- {changed.get(name, packed) if as_committed else packed} `{name}`")


main()
