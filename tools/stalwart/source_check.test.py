#!/usr/bin/env python3
"""Tests for tools/stalwart/source_check.py and for the refusals of source-published.sh.

  python3 tools/stalwart/source_check.test.py

Without the search for secrets, which is gitleaks' own work and which CI doesn't have.
"""
import hashlib
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.dont_write_bytecode = True
sys.path.insert(0, HERE)
import source_check  # noqa: E402

DUAL = "/*\n * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL\n */\n"


class SourceCheck(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        self.root = os.path.join(tmp.name, "source")
        self.words = os.path.join(tmp.name, "words")
        self.put("../words", "# remark\nsecret-host\n")
        self.put("crates/a/src/lib.rs", DUAL)
        self.put("vendor/b-1.0.0/Cargo.toml", '[package]\nname = "b"\nlicense = "MIT/Apache-2.0"\n')

    def put(self, name, text):
        path = os.path.join(self.root, name)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(text)

    def faults(self):
        words = source_check.private_words(self.words)
        return [
            *source_check.check_files(self.root),
            *source_check.check_words(self.root, words),
            *source_check.check_libraries(os.path.join(self.root, "vendor")),
        ]

    def assert_fault(self, name, text, said):
        self.assertEqual(self.faults(), [])
        self.put(name, text)
        found = self.faults()
        self.assertEqual(len(found), 1, found)
        self.assertIn(said, found[0])

    def test_a_file_under_the_enterprise_licence_alone(self):
        self.assert_fault("api/x.yml", "# SPDX-License-Identifier: LicenseRef-SEL\n", "enterprise")

    def test_a_marked_part_of_a_file(self):
        part = "// SPDX-SnippetBegin\n// SPDX-License-Identifier: LicenseRef-SEL\n"
        self.assert_fault("crates/a/src/x.rs", DUAL + part, "enterprise")

    def test_enterprise_marks_that_only_look_like_a_choice(self):
        for mark in ["LicenseRef-SEL *x", "(MIT OR X) AND LicenseRef-SEL", "LicenseRef-SEL or so"]:
            self.put("api/x.yml", f"# SPDX-License-Identifier: {mark}\n")
            self.assertEqual(len(self.faults()), 1, mark)

    def test_rules_for_the_search_for_secrets(self):
        self.assert_fault("crates/a/.gitleaks.toml", "", "belong")
        self.put("crates/a/.gitleaksignore", "")
        self.assertEqual(len(self.faults()), 2)

    def test_a_private_word_beside_an_underscore(self):
        self.assert_fault("crates/a/x.rs", "let secret-host_key = 1;", "private word")

    def test_a_private_word_in_any_case_and_in_a_library(self):
        self.assert_fault("vendor/b-1.0.0/x.rs", "// see Secret-Host", "private word")

    def test_somebodys_home(self):
        self.assert_fault("crates/a/x.txt", "/home/somebody/dev", "home")

    def test_upstreams_workflows(self):
        self.assert_fault(".github/workflows/ci.yml", "", "belong")

    def test_notes_for_agents(self):
        self.assert_fault("crates/a/CLAUDE.md", "", "belong")

    def test_a_link_out_of_the_source(self):
        os.symlink("../../secret", os.path.join(self.root, "crates/x"))
        self.assertEqual(self.faults(), ["crates/x: a link out of the source"])

    def test_a_library_that_may_not_be_passed_on(self):
        toml = '[package]\nname = "c"\nlicense = "MIT AND Proprietary"\n'
        self.assert_fault("vendor/c-1.0.0/Cargo.toml", toml, "licence")

    def test_an_empty_word_list_checks_nothing(self):
        self.put("../words", "# only a remark\n\n")
        self.assertRaises(SystemExit, self.faults)

    def test_licence_expressions(self):
        for ok in ["MIT", "GPL-3.0 OR MIT", "(MIT OR X) AND ISC", "Apache-2.0 WITH LLVM-exception"]:
            self.assertTrue(source_check.free(ok), ok)
        for bad in ["X", "MIT AND X", "MIT AND (X OR Y)", "X OR MIT AND Y"]:
            self.assertFalse(source_check.free(bad), bad)
        for broken in ["", "MIT OR", "(MIT", "MIT ISC"]:
            self.assertRaises(ValueError, source_check.free, broken)


class SourcePublished(unittest.TestCase):
    """With a curl that serves files: the last argument's part after the repository's address."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        with open(os.path.join(self.dir, "curl"), "w") as f:
            f.write(
                '#!/bin/bash\nwhile [ $# -gt 1 ]; do [ "$1" != -o ] || out="$2"; shift; done\n'
                'file="$SERVED/${1##*/}"\n[ -f "$file" ] && cat "$file" >"$out" || exit 22\n'
            )
        os.chmod(os.path.join(self.dir, "curl"), 0o755)

    def ask(self, sha):
        env = {**os.environ, "PATH": f"{self.dir}:{os.environ['PATH']}", "SERVED": self.dir}
        script = os.path.join(HERE, "source-published.sh")
        return subprocess.run(
            [script, "a" * 40, "1.2.3", sha], env=env, capture_output=True, text=True
        )

    def serve(self, name, data):
        with open(os.path.join(self.dir, name), "wb") as f:
            f.write(data)

    def test_only_the_very_archive_will_do(self):
        sha = hashlib.sha256(b"archive").hexdigest()
        self.assertIn("has no version v1.2.3-aaaaaaaaaaaa", self.ask(sha).stderr)
        self.serve("v1.2.3-" + "a" * 12, b"")
        self.assertIn("has no archive", self.ask(sha).stderr)
        self.serve(f"stalwart-source-{'a' * 40}.tar.zst", b"another")
        refused = self.ask(sha)
        self.assertIn("is another one", refused.stderr)
        self.assertNotEqual(refused.returncode, 0)
        self.serve(f"stalwart-source-{'a' * 40}.tar.zst", b"archive")
        self.assertEqual(self.ask(sha).returncode, 0)


if __name__ == "__main__":
    unittest.main()
