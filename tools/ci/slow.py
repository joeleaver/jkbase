#!/usr/bin/env python3
"""The slow tests not made quick yet, and the limit that keeps the others fast (docs/ci-tiers.md).

Usage: slow.py filter            nextest's filter expression for the tests in slow-tests.txt
       slow.py named <junit.xml>  the tests that took over NAMED, as Markdown: never a failure
       slow.py limit <junit.xml>  fails, naming them, if tests took over LIMIT: on PRs

NAMED is what a quick test should stay under; LIMIT leaves room for a slow machine. A test over the limit is run again with nothing beside it, and only that time counts: a busy machine
makes a fast test look slow. It passed already; this is a second measurement, not a second chance.
"""

import os
import pathlib
import subprocess
import sys
import xml.etree.ElementTree as ET

NAMED = 1.0  # seconds
LIMIT = 3.0
LIST = pathlib.Path(__file__).with_name("slow-tests.txt")


def listed():
    """[(crate, test)]"""
    lines = LIST.read_text(encoding="utf-8").splitlines()
    return [tuple(line.split()) for line in lines if line and not line.startswith("#")]


def times(junit):
    """{(binary, test): seconds}"""
    return {
        (suite.get("name"), case.get("name")): float(case.get("time"))
        for suite in ET.parse(junit).getroot().iter("testsuite")
        for case in suite.iter("testcase")
    }


def over(ran, limit):
    return {t: s for t, s in ran.items() if s > limit}


def alone(tests, junit):
    """The same tests' times, one after the other."""
    pathlib.Path(junit).unlink()
    which = " | ".join(f"(binary_id(={b}) & test(={t}))" for b, t in sorted(tests))
    built = os.environ.get("TARGETS", "").split()  # what the job built (targets.py)
    subprocess.run(
        ["cargo", "nextest", "run", "--workspace", *built, "--profile", "ci", "--test-threads", "1", "-E", which],
        check=True,
    )
    again = times(junit)
    if set(again) != set(tests):
        sys.exit(f"measured {len(again)} tests again, not the {len(tests)} asked for")
    return again


def named(junit):
    """The tests over NAMED, as Markdown for the run's page."""
    slow = sorted(over(times(junit), NAMED).items(), key=lambda t: -t[1])
    if not slow:
        return f"No quick test took over {NAMED:.0f} s."
    rows = [f"| `{binary}` {test} | {s:.1f} |" for (binary, test), s in slow]
    return "\n".join([f"### {len(slow)} quick tests over {NAMED:.0f} s", "", "| Test | s |", "|---|---|", *rows])


def limit(junit, measure=alone):
    slow = over(times(junit), LIMIT)
    if slow:
        print(f"over {LIMIT:.0f} s beside other tests, measured again alone: {len(slow)}", flush=True)
        again = measure(slow, junit)
        for (binary, test), s in sorted(again.items()):
            print(f"{s:6.2f} s  {binary} {test}")
        slow = over(again, LIMIT)
    for (binary, test), s in sorted(slow.items()):
        print(
            f"::error::{binary} {test} takes {s:.1f} s, over the {LIMIT:.0f} s limit: make it quick "
            "(a paused clock, a smaller amount), or drop it if it validates a design (docs/ci-tiers.md)"
        )
    return not slow


def main(argv):
    if argv[1:] == ["filter"]:
        print(" | ".join(f"(package(={c}) & test(={t}))" for c, t in listed()) or "none()")
    elif len(argv) == 3 and argv[1] == "named":
        print(named(argv[2]))
    elif len(argv) == 3 and argv[1] == "limit":
        sys.exit(0 if limit(argv[2]) else 1)
    else:
        sys.exit("usage: slow.py filter | slow.py named|limit <junit.xml>")


if __name__ == "__main__":
    main(sys.argv)
