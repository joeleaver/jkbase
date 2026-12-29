#!/usr/bin/env python3
"""How many machines the `tests` job of ci.yml spreads over: `parts=[1,2,...]` for $GITHUB_OUTPUT.

Reads `cargo nextest list --message-format json`. A small PR's tests don't need the whole fan-out;
every part must hold at least one test, because nextest fails (rightly) when it finds none to run.

Usage: parts.py <list.json>
"""

import json
import sys

# Five machines bring a full run's tests to about 4 minutes; the account runs 20 jobs at a time, and
# several PRs share those. The slowest crate, the keeper, has 190 tests of 6 seconds: two parts.
TESTS_PER_PART = 100
MAX_PARTS = 5

# The one test program that runs elsewhere (ci.yml, `substrate`): it needs cargo at run time.
ELSEWHERE = "jkbase-substrate::trybuild"


def runnable(listing):
    """Tests a part would run: not #[ignore]d, not in ELSEWHERE."""
    return sum(
        not t["ignored"]
        for suite, s in listing["rust-suites"].items()
        if suite != ELSEWHERE
        for t in s["testcases"].values()
    )


def parts(tests):
    if tests == 0:
        # A test build that lists nothing is broken, not finished.
        raise SystemExit("error: no tests to run in the archive")
    return list(range(1, min(MAX_PARTS, -(-tests // TESTS_PER_PART)) + 1))


def main(argv):
    if len(argv) != 2:
        sys.exit("usage: parts.py <list.json>")
    with open(argv[1], encoding="utf-8") as fh:
        tests = runnable(json.load(fh))
    print(f"tests to run: {tests}", file=sys.stderr)
    print(f"parts={json.dumps(parts(tests))}")


if __name__ == "__main__":
    main(sys.argv)
