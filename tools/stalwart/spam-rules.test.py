#!/usr/bin/env python3
"""Tests for tools/stalwart/spam-rules.py.

  python3 tools/stalwart/spam-rules.test.py
"""
import gzip
import json
import os
import subprocess
import sys
import tempfile
import unittest

SCRIPT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "spam-rules.py")


class SpamRules(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name

    def run_on(self, rules, out="out.gz"):
        source, out = os.path.join(self.dir, "in.gz"), os.path.join(self.dir, out)
        with gzip.open(source, "wt") as f:
            json.dump(rules, f)
        p = subprocess.run(
            [sys.executable, "-I", SCRIPT, source, out], capture_output=True, text=True
        )
        if p.returncode != 0:
            self.assertFalse(os.path.exists(out))
            return p.stderr
        with open(out, "rb") as f:
            return f.read()

    def test_leaves_out_what_asks_others(self):
        rules = {
            "SpamRule": [{"name": "a"}],
            "HttpLookup": [{"url": "https://example.com"}],
            "SpamDnsblServer": [{"zone": "bl.example.com"}],
            "MemoryLookupKey": [{"key": "k"}],
        }
        out = json.loads(gzip.decompress(self.run_on(rules)))
        self.assertEqual(out, {"SpamRule": [{"name": "a"}], "MemoryLookupKey": [{"key": "k"}]})

    def test_same_input_same_bytes(self):
        a = self.run_on({"SpamRule": [1], "SpamTag": [2]}, "a.gz")
        b = self.run_on({"SpamTag": [2], "SpamRule": [1]}, "b.gz")
        self.assertEqual(a, b)

    def test_refuses_what_it_does_not_know(self):
        self.assertIn("unknown kinds: Webhook", self.run_on({"SpamRule": [1], "Webhook": [1]}))
        self.assertIn("no rules", self.run_on({"SpamTag": [1]}))
        self.assertIn("not an object", self.run_on([1]))


if __name__ == "__main__":
    unittest.main()
