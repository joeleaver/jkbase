#!/usr/bin/env python3
"""The `build-test-lint` required check: did every job it stands for end as it should?

Reads ci.yml's `toJSON(needs)` from $NEEDS. A job must be `success`, unless `scope` (itself a
`success`) said this run doesn't need it: then it must be `skipped`. Anything else fails: a failed or
cancelled job, one skipped by mistake, one that ran although nothing asked for it, and a list of
jobs that isn't exactly the one below (a job dropped from the gate's `needs` would go unwatched).
"""

import json
import os
import sys

JOBS = {"scope", "lint", "substrate", "tests", "slow-tests"}


def wanted(scope):
    """The jobs this run needs, from scope's outputs. Only an explicit true/false narrows it."""
    if any(scope.get(k) not in ("true", "false") for k in ("docs_only", "rust", "substrate", "slow")):
        raise ValueError(f"scope's outputs are incomplete: {scope}")
    if scope["docs_only"] == "true":
        return {"scope"}
    jobs = {"scope", "lint"}
    if scope["rust"] == "true":
        jobs.add("tests")
    if scope["substrate"] == "true":
        jobs.add("substrate")
    if scope["slow"] == "true":
        jobs.add("slow-tests")
    return jobs


def problems(needs):
    if set(needs) != JOBS:
        return [f"the gate watches {sorted(needs)}, not {sorted(JOBS)}"]
    if needs["scope"]["result"] != "success":
        return [f"scope: {needs['scope']['result']}"]
    try:
        want = wanted(needs["scope"]["outputs"])
    except ValueError as e:
        return [str(e)]
    out = []
    for job in sorted(JOBS):
        expected = "success" if job in want else "skipped"
        if needs[job]["result"] != expected:
            out.append(f"{job}: {needs[job]['result']}, expected {expected}")
    return out


def main():
    needs = json.loads(os.environ["NEEDS"])
    for job, n in sorted(needs.items()):
        print(f"{job}: {n['result']}")
    bad = problems(needs)
    for b in bad:
        print(f"::error::{b}")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
