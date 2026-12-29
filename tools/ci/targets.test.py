#!/usr/bin/env python3
"""Tests of targets.py: python3 tools/ci/targets.test.py"""

import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import targets


def target(kind, name, test=True):
    return {"kind": [kind], "name": name, "test": test}


WORKSPACE = {
    "packages": [
        {"name": "server", "targets": [target("bin", "server"), target("test", "restore")]},
        {"name": "store", "targets": [target("lib", "store"), target("example", "demo", False)]},
        {"name": "mail", "targets": [target("lib", "mail"), target("bin", "mail"), target("test", "e2e")]},
        {"name": "build", "targets": [target("custom-build", "build-script-build", False)]},
    ]
}


class Flags(unittest.TestCase):
    def test_no_package_means_everything(self):
        self.assertEqual(targets.flags(WORKSPACE, []), [])

    def test_every_target_with_tests_and_no_other(self):
        for packages, want in (
            (["store"], "--lib"),
            (["server"], "--bin server --test restore"),
            (["mail", "store"], "--bin mail --lib --test e2e"),
        ):
            self.assertEqual(" ".join(targets.flags(WORKSPACE, packages)), want)

    def test_a_crate_that_is_not_there_or_has_no_tests_is_an_error(self):
        for package in ("gone", "build"):
            with self.assertRaises(SystemExit):
                targets.flags(WORKSPACE, [package])


if __name__ == "__main__":
    unittest.main()
