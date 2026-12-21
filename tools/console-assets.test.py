#!/usr/bin/env python3
"""Tests for tools/console-assets.py, run as CI runs it (a subprocess, checked by exit code),
over a copy of the real console so the repo's own index.html is never rewritten.

  python3 tools/console-assets.test.py
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

TOOLS = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(TOOLS, "console-assets.py")
CONSOLE = os.path.join(os.path.dirname(TOOLS), "sites", "console")


def run(site, *args):
    p = subprocess.run(
        [sys.executable, SCRIPT, "--site", site, *args], capture_output=True, text=True
    )
    return p.returncode, p.stderr


class Assets(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.site = os.path.join(self.tmp.name, "console")
        shutil.copytree(CONSOLE, self.site)

    def tearDown(self):
        self.tmp.cleanup()

    def path(self, rel):
        return os.path.join(self.site, rel)

    def read(self, rel):
        with open(self.path(rel), encoding="utf-8") as f:
            return f.read()

    def write(self, rel, text):
        with open(self.path(rel), "w", encoding="utf-8") as f:
            f.write(text)

    def test_the_committed_index_is_current(self):
        self.assertEqual(run(self.site, "--check"), (0, ""))

    def test_a_changed_module_is_stale_until_regenerated_and_moves_only_its_own_url(self):
        before = self.read("index.html")
        self.write("js/format.js", self.read("js/format.js") + "\n// changed\n")
        code, err = run(self.site, "--check")
        self.assertEqual(code, 1)
        self.assertIn("stale", err)
        self.assertEqual(self.read("index.html"), before, "--check never writes")
        self.assertEqual(run(self.site)[0], 0)
        self.assertEqual(run(self.site, "--check"), (0, ""))
        after = self.read("index.html")
        changed = [
            (a, b) for a, b in zip(before.splitlines(), after.splitlines()) if a != b
        ]
        self.assertEqual(len(changed), 1, changed)
        self.assertIn('"/js/format.js": "/js/format.js?v=', changed[0][1])

    def test_a_changed_stylesheet_is_stale(self):
        self.write("css/base.css", self.read("css/base.css") + "\n/* changed */\n")
        self.assertEqual(run(self.site, "--check")[0], 1)
        run(self.site)
        self.assertEqual(run(self.site, "--check")[0], 0)

    def test_a_new_module_joins_the_import_map(self):
        self.write("js/extra.js", "export const x = 1;\n")
        self.assertEqual(run(self.site, "--check")[0], 1)
        run(self.site)
        self.assertRegex(self.read("index.html"), r'"/js/extra.js": "/js/extra.js\?v=[0-9a-f]{12}"')

    def test_every_module_and_sheet_is_hashed(self):
        html = self.read("index.html")
        for root, _, files in os.walk(self.path("js")):
            for f in files:
                url = "/" + os.path.relpath(os.path.join(root, f), self.site).replace(os.sep, "/")
                self.assertRegex(html, re.escape(f'"{url}": "{url}?v=') + "[0-9a-f]{12}")
        for f in os.listdir(self.path("css")):
            self.assertRegex(html, re.escape(f'href="/css/{f}?v=') + "[0-9a-f]{12}")
        self.assertRegex(html, r'<script type="module" src="/js/main.js\?v=[0-9a-f]{12}">')

    def test_imports_that_bypass_the_map_are_refused(self):
        for bad in (
            'import { x } from "/js/api.js?v=1";\n',
            'import { x } from "https://cdn.example/x.js";\n',
            'import { x } from "./no-such.js";\n',
            'const m = await import("./api.js");\n',
        ):
            with self.subTest(bad=bad):
                self.write("js/extra.js", bad)
                code, err = run(self.site, "--check")
                self.assertEqual(code, 1)
                self.assertIn("js/extra.js", err)

    def test_an_import_quoted_in_a_string_is_not_one(self):
        self.write("js/extra.js", "var s = 'import { C } from \"@jkbase/objectstore\";';\n")
        self.assertEqual(run(self.site)[0], 0)

    def test_an_unlinked_sheet_or_a_stray_script_is_refused(self):
        self.write("css/extra.css", "a {}\n")
        code, err = run(self.site, "--check")
        self.assertEqual(code, 1)
        self.assertIn("css/extra.css", err)
        os.remove(self.path("css/extra.css"))
        html = self.read("index.html").replace(
            "</head>", '<script type="module" src="/js/api.js"></script>\n</head>'
        )
        self.write("index.html", html)
        code, err = run(self.site, "--check")
        self.assertEqual(code, 1)
        self.assertIn("outside the console-assets block", err)


if __name__ == "__main__":
    unittest.main()
