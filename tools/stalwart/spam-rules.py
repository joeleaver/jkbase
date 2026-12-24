#!/usr/bin/env python3
"""Make the spam rules a mail VM gets from Stalwart's published ones.

  python3 -I tools/stalwart/spam-rules.py <spam-filter-rules.json.gz> <out.json.gz>

Leaves out the kinds that would have the VM ask someone else about a message: lists fetched over
HTTP and DNS block lists (the edge has already asked those that matter). A kind this script doesn't
know is an error, so that a new release can't bring a new way out unseen. The same input always
gives the same bytes.
"""
import gzip
import io
import json
import sys

KEPT = {"SpamRule", "SpamTag", "SpamFileExtension", "MemoryLookupKey"}
LEFT_OUT = {"HttpLookup", "SpamDnsblServer"}


def filtered(rules):
    if not isinstance(rules, dict):
        raise ValueError("not an object of kinds")
    unknown = set(rules) - KEPT - LEFT_OUT
    if unknown:
        raise ValueError(f"unknown kinds: {', '.join(sorted(unknown))}")
    kept = {kind: rules[kind] for kind in sorted(KEPT) if rules.get(kind)}
    if "SpamRule" not in kept:
        raise ValueError("no rules")
    return kept


def main(source, out):
    with gzip.open(source) as f:
        kept = filtered(json.load(f))
    data = io.BytesIO()
    # No name and no time in the header: they would change the bytes from bake to bake.
    with gzip.GzipFile(filename="", mode="wb", fileobj=data, mtime=0) as f:
        f.write(json.dumps(kept, separators=(",", ":"), sort_keys=True).encode())
    with open(out, "wb") as f:
        f.write(data.getvalue())
    print(json.dumps({kind: len(items) for kind, items in kept.items()}))


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    try:
        main(*sys.argv[1:])
    except (ValueError, OSError) as e:
        sys.exit(f"spam-rules: {e}")
