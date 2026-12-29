#!/usr/bin/env python3
"""How long a CI run took and its slowest tests, as Markdown: so growth gets noticed.

Usage: times.py <dir of the parts' JUnit files> <run's start, ISO 8601> [<minutes it should take>]
Over that time it also prints a warning annotation (on stderr), never a failure.
"""

import datetime
import pathlib
import sys
import xml.etree.ElementTree as ET

SLOWEST = 10


def tests(directory):
    """(seconds, crate, test) of every test in the reports."""
    return [
        (float(case.get("time")), suite.get("name"), case.get("name"))
        for f in pathlib.Path(directory).rglob("*.xml")
        for suite in ET.parse(f).getroot().iter("testsuite")
        for case in suite.iter("testcase")
    ]


def report(ran, minutes):
    out = [f"### {minutes:.1f} minutes, {len(ran)} tests taking {sum(t[0] for t in ran):.0f} s together", ""]
    if ran:
        out += ["| Slowest tests | s |", "|---|---|"]
        out += [f"| `{suite}` {name} | {s:.1f} |" for s, suite, name in sorted(ran, reverse=True)[:SLOWEST]]
    return "\n".join(out)


def main(argv):
    if len(argv) not in (3, 4):
        sys.exit("usage: times.py <dir> <start> [<minutes>]")
    start = datetime.datetime.fromisoformat(argv[2].replace("Z", "+00:00"))
    minutes = (datetime.datetime.now(datetime.timezone.utc) - start).total_seconds() / 60
    print(report(tests(argv[1]), minutes))
    if len(argv) == 4 and minutes > float(argv[3]):
        print(f"::warning::this run took {minutes:.1f} minutes, over the {argv[3]} it should", file=sys.stderr)


if __name__ == "__main__":
    main(sys.argv)
