#!/usr/bin/env python3
"""Tests for slow.py: python3 tools/ci/slow.test.py"""

import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import slow  # noqa: E402


class Slow(unittest.TestCase):
    def test_only_a_test_slow_by_itself_fails_the_run(self):
        with tempfile.NamedTemporaryFile("w", suffix=".xml") as f:
            f.write('<testsuites><testsuite name="a"><testcase name="m::x" time="3.4"/>'
                    '<testcase name="m::z" time="1.4"/>'
                    '<testcase name="m::y" time="0.2"/></testsuite></testsuites>')
            f.flush()
            self.assertTrue(slow.limit(f.name, lambda tests, _: {t: 1.7 for t in tests}))
            self.assertFalse(slow.limit(f.name, lambda tests, _: {t: 3.2 for t in tests}))
            said = slow.named(f.name)
            self.assertEqual([t in said for t in ("m::x", "m::y", "m::z")], [True, False, True])

    def test_the_list_is_sorted_with_nothing_twice(self):
        names = slow.listed()
        self.assertEqual(names, sorted(set(names)))
        self.assertTrue(all(len(n) == 2 for n in names), "crate, test")


if __name__ == "__main__":
    unittest.main()
