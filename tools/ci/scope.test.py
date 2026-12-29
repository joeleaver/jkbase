#!/usr/bin/env python3
"""Tests for tools/ci/scope.py: what a PR's CI covers. Run: python3 tools/ci/scope.test.py"""

import importlib.util
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
spec = importlib.util.spec_from_file_location("scope", os.path.join(HERE, "scope.py"))
scope = importlib.util.module_from_spec(spec)
sys.path.insert(0, HERE)  # its `import slow`
spec.loader.exec_module(scope)

PKGS = {
    "jkbase-common": "crates/jkbase-common/",
    "jkbase-control": "crates/jkbase-control/",
    "jkbase-server": "crates/jkbase-server/",
    "jkbase-cli": "crates/jkbase-cli/",
    "jkbase-substrate": "crates/jkbase-substrate/",
    "jkbase-objectstore-client": "sdk/rust/",
}


def run(files, compiled_md=()):
    orig = (scope.changed_files, scope.workspace, scope.included_markdown)
    scope.changed_files = lambda base: list(files)
    scope.workspace = lambda root: PKGS
    scope.included_markdown = lambda root: set(compiled_md)
    try:
        return scope.render(scope.scope("pr", "BASE", "/repo"))
    finally:
        scope.changed_files, scope.workspace, scope.included_markdown = orig


class DocsOnly(unittest.TestCase):
    def test_docs_paths_pass_without_building(self):
        for files in (
            ["CLAUDE.md"],
            ["docs/ci-tiers.md", "docs/diagram.svg"],
            [".claude/rules/x.md", "README.md", "crates/jkbase-cli/NOTES.md"],
        ):
            self.assertEqual(run(files)["docs_only"], "true", files)

    def test_any_code_or_config_is_not_docs_only(self):
        for f in (
            ".github/workflows/ci.yml",
            "Cargo.toml",
            "Cargo.lock",
            "tools/ci/scope.py",
            "crates/jkbase-common/src/lib.rs",
            ".claude/settings.json",
        ):
            self.assertEqual(run(["docs/a.md", f])["docs_only"], "false", f)

    def test_compiled_markdown_is_code(self):
        out = run(["crates/jkbase-cli/README.md"], compiled_md={"crates/jkbase-cli/README.md"})
        self.assertEqual(out["docs_only"], "false")
        self.assertEqual(out["tests"], "package(=jkbase-cli)")

    def test_docs_mode_agrees_and_needs_no_cargo(self):
        orig = (scope.changed_files, scope.workspace, scope.included_markdown)
        scope.workspace = lambda root: self.fail("docs mode must not run cargo metadata")
        scope.included_markdown = lambda root: set()
        try:
            for files, want in ((["docs/a.md"], True), (["docs/a.md", "x.rs"], False), ([], False)):
                scope.changed_files = lambda base, f=files: list(f)
                self.assertIs(scope.docs_only("BASE", "/repo"), want, files)
        finally:
            scope.changed_files, scope.workspace, scope.included_markdown = orig

    def test_empty_diff_runs_everything(self):
        out = run([])
        self.assertEqual((out["docs_only"], out["tests"]), ("false", "all()"))


class Selection(unittest.TestCase):
    def test_leaf_crate_alone(self):
        out = run(["crates/jkbase-cli/src/main.rs"])
        self.assertEqual((out["slow"], out["tests"]), ("false", "package(=jkbase-cli)"))
        self.assertEqual(out["substrate"], "false")

    def test_dependents_are_left_to_the_landing_run(self):
        self.assertEqual(run(["crates/jkbase-common/src/lib.rs"])["tests"], "package(=jkbase-common)")

    def test_the_few_that_run_their_readers_too(self):
        out = run(["crates/jkbase-control/src/lib.rs"])
        self.assertEqual(out["tests"], "package(=jkbase-control) | package(=jkbase-copycheck)")

    def test_slow_tests_run_with_their_own_crate_only(self):
        orig, scope.slow.listed = scope.slow.listed, lambda: [("jkbase-server", "a::b")]
        try:
            for crates, want in ((["server", "cli"], ("true", "jkbase-server")), (["cli"], ("false", ""))):
                out = run([f"crates/jkbase-{c}/src/main.rs" for c in crates])
                self.assertEqual((out["slow"], out["slow_packages"]), want)
        finally:
            scope.slow.listed = orig
        self.assertEqual(run(["tools/start-check.sh"])["ops"], "true")

    def test_substrate_flag(self):
        self.assertEqual(run(["crates/jkbase-substrate/src/lib.rs"])["substrate"], "true")

    def test_a_path_of_no_crate_adds_only_the_crate_whose_tests_read_it(self):
        for f, also in (
            ("Cargo.lock", ""),
            ("rust-toolchain.toml", ""),
            ("tools/dev", ""),
            ("images/x", ""),
            (".github/workflows/ci.yml", " | package(=jkbase-routing)"),
        ):
            out = run(["crates/jkbase-cli/src/main.rs", f])
            self.assertEqual((out["slow"], out["tests"]), ("false", "package(=jkbase-cli)" + also), f)
            self.assertEqual(run([f])["rust"], str(bool(also)).lower(), f)
            self.assertEqual(run([f])["docs_only"], "false", f)
        self.assertEqual(run(["sites/www/install.sh"])["tests"], "package(=jkbase-cli)")

    def test_every_crate_named_here_exists(self):
        root = os.path.join(HERE, "../..")
        named = set(scope.ALSO) | {n for v in scope.ALSO.values() for n in v} | {n for _, n in scope.READ_BY}
        self.assertLessEqual(named | {"jkbase-server"}, set(scope.workspace(root)))
        for path, _ in scope.READ_BY:
            self.assertTrue(os.path.exists(f"{root}/{path}"), path)

    def test_js_sdk_only_skips_rust_tests(self):
        out = run(["sdk/js/objectstore.mjs"])
        self.assertEqual((out["docs_only"], out["ops"], out["rust"]), ("false", "false", "false"))

    def test_sdk_rust_is_a_crate_not_js(self):
        self.assertEqual(run(["sdk/rust/src/lib.rs"])["tests"], "package(=jkbase-objectstore-client)")

    def test_push_is_always_full(self):
        out = scope.render(scope.scope("push", None, "/repo"))
        self.assertEqual((out["docs_only"], out["ops"], out["slow"], out["tests"]), ("false", "true", "true", "all()"))
        self.assertEqual((out["packages"], out["slow_packages"]), ("", ""))


class RealGit(unittest.TestCase):
    """changed_files and included_markdown against a real repository, not stubs."""

    def test_rename_lists_both_paths_and_included_md_resolves(self):
        with tempfile.TemporaryDirectory() as d:
            g = lambda *a: subprocess.run(["git", "-C", d, *a], check=True, capture_output=True)
            g("init", "-q")
            g("config", "user.email", "t@t")
            g("config", "user.name", "t")
            os.makedirs(f"{d}/crates/a/src/target")
            os.makedirs(f"{d}/crates/a/target")
            open(f"{d}/crates/a/Cargo.toml", "w").write("")
            open(f"{d}/crates/a/src/lib.rs", "w").write('#![doc = include_str!("../README.md")]\n')
            # A source module named `target` is scanned; a crate's build dir is not.
            open(f"{d}/crates/a/src/target/m.rs", "w").write('include_str!("../../M.md")\n')
            open(f"{d}/crates/a/target/x.rs", "w").write('include_str!("../IGNORED.md")\n')
            open(f"{d}/crates/a/README.md", "w").write("x\n")
            open(f"{d}/crates/a/old.txt", "w").write("x\n")
            g("add", "-A")
            g("commit", "-qm", "a")
            g("mv", "crates/a/old.txt", "docs-new.txt")
            g("commit", "-qm", "b")
            cwd = os.getcwd()
            os.chdir(d)
            try:
                self.assertEqual(sorted(scope.changed_files("HEAD~1")), ["crates/a/old.txt", "docs-new.txt"])
            finally:
                os.chdir(cwd)
            self.assertEqual(scope.included_markdown(d), {"crates/a/README.md", "crates/a/M.md"})

    def test_markdown_a_crate_names_is_code(self):
        with tempfile.TemporaryDirectory() as d:
            os.makedirs(f"{d}/crates/a/src")
            os.makedirs(f"{d}/crates/a/tests/data")
            os.makedirs(f"{d}/docs")
            open(f"{d}/crates/a/Cargo.toml", "w").write("")
            # Not a plain include_str! literal: only the mention check can see it.
            open(f"{d}/crates/a/src/lib.rs", "w").write('const P: &str = concat!(env!("X"), "/USED.md");\n')
            for f in ("crates/a/USED.md", "crates/a/tests/data/USED.md", "crates/a/OTHER.md", "docs/USED.md"):
                open(f"{d}/{f}", "w").write("x\n")
            self.assertFalse(scope.is_doc("crates/a/USED.md", set(), d))
            self.assertFalse(scope.is_doc("crates/a/tests/data/USED.md", set(), d))
            self.assertTrue(scope.is_doc("crates/a/OTHER.md", set(), d))
            # Outside every crate the rule's docs paths stay docs (a literal include is still caught).
            self.assertTrue(scope.is_doc("docs/USED.md", set(), d))
            self.assertTrue(scope.is_doc("README.md", set(), d))


if __name__ == "__main__":
    unittest.main()
