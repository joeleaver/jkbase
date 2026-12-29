#!/usr/bin/env python3
"""Tests for parts.py: python3 tools/ci/parts.test.py"""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import parts  # noqa: E402


class Parts(unittest.TestCase):
    def test_every_part_has_a_test_and_the_fan_out_is_bounded(self):
        for n in (1, 2, 999, 1000, 1001, 5000, 100000):
            p = parts.parts(n)
            self.assertEqual(p, list(range(1, len(p) + 1)))
            self.assertTrue(1 <= len(p) <= min(n, parts.MAX_PARTS), n)
        self.assertEqual(len(parts.parts(1000)), 1)
        self.assertEqual(len(parts.parts(1001)), 2)

    def test_nothing_to_run_is_an_error(self):
        with self.assertRaises(SystemExit):
            parts.parts(0)

    def test_counts_only_what_a_part_runs(self):
        listing = {
            "rust-suites": {
                "a": {"testcases": {"x": {"ignored": False}, "y": {"ignored": True}}},
                parts.ELSEWHERE: {"testcases": {"z": {"ignored": False}}},
            }
        }
        self.assertEqual(parts.runnable(listing), 1)


if __name__ == "__main__":
    unittest.main()
