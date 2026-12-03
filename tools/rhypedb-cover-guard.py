#!/usr/bin/env python3
"""Engine-downgrade guard for tools/ship-rhypedb-layer.sh: may this host's managed-DB engine
be swapped to the one being shipped, given the schemas its tenants deploy?

  rhypedb-cover-guard.py <data-dir> <ship-version|""> [--engine-reads-cover-false]

rhypedb < 0.3.0 can't open a store whose schema used `@indexed(cover: …)` — not even after the
parameter is removed, until 0.3.0 has opened it once without it. A tenant rollback can never
downgrade the engine (activation re-plans layers from the host's CURRENT platform.json), so
shipping an older layer is the only way to strand those stores. The guard therefore refuses
exactly an engine DOWNGRADE BELOW 0.3.0 while any schema on the host uses the parameter:

  - the shipped engine is >= 0.3.0                  → allowed, nothing scanned;
  - the live engine is known and < 0.3.0            → allowed: not a downgrade below 0.3.0;
  - otherwise (shipped < 0.3.0 or unknown, live >= 0.3.0 or unknown) the schemas are scanned,
    and any hit — or any error while scanning — refuses, unless --engine-reads-cover-false
    asserts the shipped engine reads them after all.
Versions come from `runtimes.rhypedb.engine_version` (stamped by build-base-layer.sh): the
shipped one is passed in, the live one is read from <data-dir>/baselayers/platform.json. A
missing or unparseable version is UNKNOWN and treated as the unsafe side.

Scanned: every deployment a tenant can be live on or roll back to —
<data-dir>/hosting/*/live and <data-dir>/hosting/*/deployments/* (live is a symlink into it).
In each, `_database.json` (if present) marks a managed DB: it must parse as a JSON object and
the staged `_database/schema.rhype` must be readable. The build stages the tenant's schema and
rules under those fixed names whatever their source paths (`stage_db_file` in
build_orchestrator/run.rs; the `POST /projects/{id}/db/schema` handler in
jkbase-control/src/api/db.rs writes the same name), so the manifest's `schema`
/ `rules` fields — the tenant's jkbase.toml source paths — are never used here. Every
`_database/*.rhype` (schema.rhype, rules.rhype if present) is read. A hit is a parenthesised `@indexed(` in the
raw text OR in the text with `//` comments stripped: rhypedb's `@indexed` takes exactly one
argument, `cover:`, so any parenthesised form uses it. That over-matches (a comment or string
mentioning it counts), never under-matches: the guard fails closed.

Exit: 0 allowed · 1 refused (hit) · 2 refused (scan error / bad usage).
"""
import json
import os
import re
import sys

COVER_SINCE = (0, 3, 0)
INDEXED_ARGS = re.compile(r"@indexed\s*\(")
LINE_COMMENT = re.compile(r"//[^\n]*")
STAGED_SCHEMA = "schema.rhype"  # the fixed name the build stages a [database] schema under


def parse_version(v):
    """'X.Y.Z' → comparable key; a pre-release sorts below its release. None if unknown."""
    m = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?", v or "")
    if not m:
        return None
    return (int(m[1]), int(m[2]), int(m[3]), 0 if m[4] else 1)


def reads_cover(key):
    return key is not None and key >= COVER_SINCE + (1,)


def live_engine_version(data_dir):
    try:
        with open(os.path.join(data_dir, "baselayers", "platform.json")) as f:
            entry = json.load(f)["runtimes"].get("rhypedb") or {}
        return entry.get("engine_version")
    except (OSError, ValueError, KeyError, AttributeError) as e:
        print(f"[guard] can't read the live engine version: {e}", file=sys.stderr)
        return None


def deployments(data_dir):
    """Every deployment dir a project can be live on or roll back to (realpath-deduplicated)."""
    hosting = os.path.join(data_dir, "hosting")
    out = {}
    for proj in sorted(os.listdir(hosting)):  # OSError propagates: fail closed
        pdir = os.path.join(hosting, proj)
        if not os.path.isdir(pdir):
            continue
        live = os.path.join(pdir, "live")
        if os.path.lexists(live):
            out.setdefault(os.path.realpath(live), live)
        deps = os.path.join(pdir, "deployments")
        if os.path.lexists(deps):
            for d in sorted(os.listdir(deps)):
                path = os.path.join(deps, d)
                if os.path.isdir(path):
                    out.setdefault(os.path.realpath(path), path)
    return list(out.values())


def scan(data_dir):
    """→ (hits, errors): schema files using `@indexed(…)`, and anything that couldn't be checked."""
    hits, errors = [], []
    try:
        dirs = deployments(data_dir)
    except OSError as e:
        return hits, [f"listing {data_dir}/hosting: {e}"]
    for d in dirs:
        db_dir = os.path.join(d, "_database")
        manifest = os.path.join(d, "_database.json")
        files = set()
        if os.path.lexists(manifest):
            # Only "does this deployment run a DB?" comes from the manifest: its `schema` field is
            # the tenant's SOURCE path (e.g. "db/schema.rhype"), not the staged name.
            try:
                with open(manifest) as f:
                    if not isinstance(json.load(f), dict):
                        raise ValueError("not a JSON object")
                files.add(os.path.join(db_dir, STAGED_SCHEMA))
            except (OSError, ValueError) as e:
                errors.append(f"{manifest}: {e}")
                continue
        if os.path.lexists(db_dir):
            try:
                files.update(os.path.join(db_dir, n) for n in os.listdir(db_dir) if n.endswith(".rhype"))
            except OSError as e:
                errors.append(f"{db_dir}: {e}")
                continue
        for path in sorted(files):
            try:
                with open(path, encoding="utf-8", errors="replace") as f:
                    text = f.read()
            except OSError as e:
                errors.append(f"{path}: {e}")
                continue
            if INDEXED_ARGS.search(text) or INDEXED_ARGS.search(LINE_COMMENT.sub("", text)):
                hits.append(path)
    return hits, errors


def main(argv):
    args = [a for a in argv if a != "--engine-reads-cover-false"]
    cover_ok = len(args) != len(argv)
    if len(args) != 2:
        print(__doc__.split("\n\n")[1], file=sys.stderr)
        return 2
    data_dir, ship_raw = args
    live_raw = live_engine_version(data_dir)
    ship, live = parse_version(ship_raw), parse_version(live_raw)
    print(f"[guard] engine {live_raw or '(unknown)'} → {ship_raw or '(unknown)'}")

    if reads_cover(ship):
        print("[guard] the shipped engine reads @indexed(cover: …): no downgrade risk")
        return 0
    if live is not None and not reads_cover(live):
        print(f"[guard] the live engine is already < {'.'.join(map(str, COVER_SINCE))}: not a downgrade below it")
        return 0

    hits, errors = scan(data_dir)
    for h in hits:
        print(f"[guard]   uses @indexed(cover: …): {h}")
    for e in errors:
        print(f"[guard]   could not check: {e}", file=sys.stderr)
    if not hits and not errors:
        print("[guard] no deployed schema uses @indexed(cover: …)")
        return 0
    if cover_ok:
        print("[guard] --engine-reads-cover-false: proceeding on the operator's word")
        return 0
    why = "schemas above use @indexed(cover: …)" if hits else "the schemas could not all be checked"
    print(
        f"[guard] refusing: this may downgrade the engine below 0.3.0 and {why}. Ship an engine "
        "that reads them (or pass --engine-reads-cover-false if it does).",
        file=sys.stderr,
    )
    return 1 if hits and not errors else 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
