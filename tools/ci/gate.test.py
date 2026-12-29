#!/usr/bin/env python3
"""Tests for gate.py: python3 tools/ci/gate.test.py"""

import os
import re
import sys
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import gate  # noqa: E402


def needs(scope=("false", "true", "true", "true"), **results):
    """A run whose scope said (docs_only, rust, substrate, slow), all jobs green but for `results`."""
    n = {j: {"result": "success", "outputs": {}} for j in gate.JOBS}
    n["scope"]["outputs"] = dict(zip(("docs_only", "rust", "substrate", "slow"), scope))
    for job, r in results.items():
        n[job.replace("_", "-")]["result"] = r
    return n


class Gate(unittest.TestCase):
    def test_a_full_run_needs_every_job(self):
        self.assertEqual(gate.problems(needs()), [])
        for job in gate.JOBS:
            for r in ("failure", "cancelled", "skipped", ""):
                self.assertTrue(gate.problems(needs(**{job.replace("-", "_"): r})), (job, r))

    def test_docs_only_passes_with_nothing_built(self):
        off = dict.fromkeys(("lint", "substrate", "tests", "slow_tests"), "skipped")
        self.assertEqual(gate.problems(needs(("true", "false", "false", "false"), **off)), [])
        self.assertTrue(gate.problems(needs(("false", "false", "false", "false"), **off)), "no lint")

    def test_jobs_scope_leaves_out(self):
        off = {"substrate": "skipped", "slow_tests": "skipped"}
        self.assertEqual(gate.problems(needs(("false", "true", "false", "false"), **off)), [])
        off |= {"tests": "skipped"}
        self.assertEqual(gate.problems(needs(("false", "false", "false", "false"), **off)), [])

    def test_unknown_scope_or_job_list_fails(self):
        self.assertTrue(gate.problems(needs(("", "true", "true", "true"))))
        n = needs()
        del n["tests"]
        self.assertTrue(gate.problems(n))
        self.assertTrue(gate.problems(needs() | {"new": {"result": "success", "outputs": {}}}))

    def test_ci_yml_runs_the_gate_over_these_jobs_whatever_happens(self):
        with open(os.path.join(HERE, "../../.github/workflows/ci.yml"), encoding="utf-8") as fh:
            job = re.search(r"\n  build-test-lint:\n(.*?)\n    steps:", fh.read(), re.S).group(1)
        listed = re.search(r"needs: \[(.*)\]", job).group(1)
        self.assertEqual(set(listed.split(", ")), gate.JOBS)
        self.assertIn("if: always()", job)
        self.assertIn("name: ${{ github.event.pull_request.draft && 'draft-lint' || 'build-test-lint' }}", job)

    def test_a_landing_needs_the_slow_tests(self):
        with open(os.path.join(HERE, "../../.github/workflows/ci.yml"), encoding="utf-8") as fh:
            job = re.search(r"\n  landing-gate:\n(.*?)\n    steps:", fh.read(), re.S).group(1)
        listed = re.search(r"needs: \[(.*)\]", job).group(1).split(", ")
        self.assertEqual(set(listed), {"build-test-lint", "slow-tests", "js-sdk", "tools", "backup-watch-systemd-255"})


if __name__ == "__main__":
    unittest.main()
