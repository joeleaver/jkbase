#!/usr/bin/env python3
"""What a CI run must cover: the first step of every required job (docs/ci-tiers.md).

Prints `key=value` lines for $GITHUB_OUTPUT:
  docs_only  true when every changed path is documentation: the job then passes without
             building. Required checks must PASS on a docs-only PR, never sit skipped or pending,
             so this lives inside each job, never in a workflow-level `paths-ignore`.
  full       true when the whole workspace is tested: every push (the landing tier).
  test_args  the `cargo test` package selection: `--workspace`, or on a PR `-p` for each crate whose
             files changed, plus ALSO and READ_BY below. The crates that depend on a changed one are
             left to the landing run (Joe's decision, 2026-12-29: a PR waits only for the tests of
             what it changes); clippy still compiles the whole workspace on every PR.
  rust       false when no Rust crate is selected: no test is built, while clippy still runs.
  substrate  true when jkbase-substrate is selected, so its feature-gated backends run too.

A diff it can't compute is an error (the job goes red), and an empty one runs everything: neither is
ever taken for "nothing changed".

Usage: scope.py push              (landing / release runs: everything)
       scope.py pr <base-rev>     (diff <base-rev>..HEAD)
       scope.py docs <base-rev>   (only `docs_only`; never runs cargo, for the non-Rust jobs)
"""

import json
import os
import re
import subprocess
import sys

# Documentation, per Joe's docs-only rule. A `.md` that Rust code `include_str!`s is NOT docs: it
# compiles into a crate and its doctests run (see `included_markdown`).
DOC_PREFIXES = ("docs/", ".claude/rules/")
DOC_FILES = ("CLAUDE.md",)

# Crates whose tests also run on a PR that changes the one on the left: where a mistake means a
# forged request or lost data, and only the reader's own tests would show it.
ALSO = {
    # The keeper and the restores can open only what this sealed: the backup format's round trips.
    "jkbase-seal": ("jkbase-backup",),
    # Requests signed with it, checked by the object store that verifies them.
    "jkbase-sigv4": ("jkbase-objectstore-client",),
    # The keeper deletes old copies by what these records say.
    "jkbase-backup": ("jkbase-keeper",),
    # The check that a backed-up control store, and a project's files, can be opened again.
    "jkbase-control": ("jkbase-copycheck",),
    "jkbase-objectstore": ("jkbase-copycheck",),
}

# Files outside a crate that its tests read, and what makes the test machinery itself: a change to CI
# runs one small crate through it, or a broken `tests` job would show only on develop.
READ_BY = (
    ("sites/www/", "jkbase-cli"),
    ("images/stalwart/settings.json", "jkbase-agent"),
    ("tools/build-runner.sh", "jkbuild-types"),
    (".github/", "jkbase-routing"),
    (".config/nextest.toml", "jkbase-routing"),
    ("tools/ci/", "jkbase-routing"),
)

INCLUDE_RE = re.compile(r'include_(?:str|bytes)!\(\s*"([^"]+\.md)"\s*\)')


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


def changed_files(base):
    # --no-renames: a rename lists BOTH its old and new path, so moving a file out of a crate
    # still selects that crate.
    out = git("diff", "--name-only", "--no-renames", f"{base}", "HEAD")
    return [p for p in out.splitlines() if p]


def included_markdown(root):
    """Repo-relative paths of `.md` files that Rust code compiles in via include_str!/include_bytes!."""
    found = set()
    for top in ("crates", "sdk"):
        for d, dirs, files in os.walk(os.path.join(root, top)):
            if os.path.exists(os.path.join(d, "Cargo.toml")):
                dirs[:] = [x for x in dirs if x != "target"]  # a crate's build output, not source
            for f in files:
                if not f.endswith(".rs"):
                    continue
                src = os.path.join(d, f)
                with open(src, encoding="utf-8", errors="replace") as fh:
                    for rel in INCLUDE_RE.findall(fh.read()):
                        found.add(os.path.relpath(os.path.normpath(os.path.join(d, rel)), root))
    return found


def crate_dir(path, root):
    """Nearest ancestor directory of `path` holding a Cargo.toml (repo-relative), or None."""
    d = os.path.dirname(path)
    while d:
        if os.path.exists(os.path.join(root, d, "Cargo.toml")):
            return d
        d = os.path.dirname(d)
    return None


def named_in_crate(path, root):
    """True when a `.md` inside a crate is named by any of that crate's `.rs` files.

    Catches what the include_str! regex can't (raw strings, concat!, a test reading the file at
    runtime): such a file counts as code. Errs wide: a mere mention only costs that crate's tests.
    """
    crate = crate_dir(path, root)
    if crate is None:
        return False
    name = os.path.basename(path)
    for d, dirs, files in os.walk(os.path.join(root, crate)):
        if os.path.exists(os.path.join(d, "Cargo.toml")):
            dirs[:] = [x for x in dirs if x != "target"]
        for f in files:
            if f.endswith(".rs"):
                with open(os.path.join(d, f), encoding="utf-8", errors="replace") as fh:
                    if name in fh.read():
                        return True
    return False


def is_doc(path, compiled_md, root=None):
    if path in compiled_md:
        return False
    if path.startswith(DOC_PREFIXES) or path in DOC_FILES:
        return True
    return path.endswith(".md") and not (root and named_in_crate(path, root))


def workspace(root):
    """Each package's name and its directory, repo-relative."""
    meta = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--no-deps", "--offline"],
            check=True,
            capture_output=True,
            text=True,
            cwd=root,
        ).stdout
    )
    pkgs = {}
    for p in meta["packages"]:
        pkgs[p["name"]] = os.path.relpath(os.path.dirname(p["manifest_path"]), root) + "/"
    return pkgs


def owner(path, pkgs):
    """The package whose directory holds `path` (deepest wins: sdk/rust is not nested, but be exact)."""
    best = None
    for name, pkg_dir in pkgs.items():
        if path.startswith(pkg_dir) and (best is None or len(pkg_dir) > len(pkgs[best])):
            best = name
    return best


def docs_only(base, root):
    files = changed_files(base)
    compiled_md = included_markdown(root)
    return bool(files) and all(is_doc(f, compiled_md, root) for f in files)


def scope(mode, base, root):
    if mode == "push":
        return {"docs_only": False, "full": True, "packages": None}
    files = changed_files(base)
    if not files:
        # An empty diff is not "docs only": it is a state this script doesn't expect. Run it all.
        return {"docs_only": False, "full": True, "packages": None}
    compiled_md = included_markdown(root)
    code = [f for f in files if not is_doc(f, compiled_md, root)]
    if not code:
        return {"docs_only": True, "full": False, "packages": set()}
    pkgs = workspace(root)
    selected = {owner(f, pkgs) for f in code} - {None}
    selected |= {name for f in code for prefix, name in READ_BY if f.startswith(prefix)}
    selected |= {name for changed in set(selected) for name in ALSO.get(changed, ())}
    return {"docs_only": False, "full": False, "packages": selected}


def render(s):
    if s["full"]:
        test_args, substrate = "--workspace", True
    else:
        test_args = " ".join(f"-p {p}" for p in sorted(s["packages"]))
        substrate = "jkbase-substrate" in s["packages"]
    rust = s["full"] or bool(s["packages"])
    return {
        "docs_only": str(s["docs_only"]).lower(),
        "rust": str(rust).lower(),
        "full": str(s["full"]).lower(),
        "test_args": test_args,
        "substrate": str(substrate).lower(),
    }


def main(argv):
    if len(argv) == 2 and argv[1] == "push":
        mode, base = "push", None
    elif len(argv) == 3 and argv[1] in ("pr", "docs"):
        mode, base = argv[1], argv[2]
    else:
        sys.exit("usage: scope.py push | scope.py pr <base-rev> | scope.py docs <base-rev>")
    root = git("rev-parse", "--show-toplevel").strip()
    if mode == "docs":
        print(f"docs_only={str(docs_only(base, root)).lower()}")
        return
    for k, v in render(scope(mode, base, root)).items():
        print(f"{k}={v}")


if __name__ == "__main__":
    main(sys.argv)
