#!/usr/bin/env python3
"""Tests for tools/rhypedb-cover-guard.py, run as ship-rhypedb-layer.sh runs it (a subprocess
over a data dir, checked by exit code). Fixtures mirror what the build stages: `_database.json`
carries the tenant's jkbase.toml SOURCE paths, while the files sit at the fixed names
`_database/schema.rhype` / `_database/rules.rhype`.

  python3 tools/rhypedb-cover-guard.test.py
"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

GUARD = os.path.join(os.path.dirname(os.path.abspath(__file__)), "rhypedb-cover-guard.py")
PLAIN = "type User { name: String @indexed }\n"
COVER = "type User { name: String @indexed(cover: [email]) email: String }\n"


class Guard(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.data = self.tmp.name
        os.makedirs(os.path.join(self.data, "baselayers"))
        os.makedirs(os.path.join(self.data, "hosting"))
        self.set_live("0.3.0")

    def tearDown(self):
        self.tmp.cleanup()

    def set_live(self, version):
        with open(os.path.join(self.data, "baselayers", "platform.json"), "w") as f:
            json.dump({"runtimes": {"rhypedb": {"engine_version": version}}}, f)

    def deploy(self, project, manifest=None, files=None, version="v1"):
        """A deployment dir + `live` symlink to it, staged like the build stages one."""
        d = os.path.join(self.data, "hosting", project, "deployments", version)
        os.makedirs(d)
        if manifest is not None:
            with open(os.path.join(d, "_database.json"), "w") as f:
                f.write(manifest if isinstance(manifest, str) else json.dumps(manifest))
        if files is not None:
            os.makedirs(os.path.join(d, "_database"))
            for name, text in files.items():
                with open(os.path.join(d, "_database", name), "w") as f:
                    f.write(text)
        live = os.path.join(self.data, "hosting", project, "live")
        if not os.path.lexists(live):
            os.symlink(d, live)
        return d

    def run_guard(self, ship="0.2.1", *flags):
        r = subprocess.run(
            [sys.executable, "-I", GUARD, self.data, ship, *flags], capture_output=True, text=True
        )
        return r.returncode

    # Version gating: nothing scanned when no downgrade below 0.3.0 is possible.

    def test_shipping_cover_reader_skips_scan(self):
        self.deploy("p", {"schema": "db/schema.rhype"}, {"schema.rhype": COVER})
        self.assertEqual(self.run_guard("0.3.0"), 0)

    def test_live_already_below_cover(self):
        self.set_live("0.2.1")
        self.deploy("p", {"schema": "db/schema.rhype"}, {"schema.rhype": COVER})
        self.assertEqual(self.run_guard("0.2.0"), 0)

    def test_unknown_live_version_scans(self):
        self.set_live("not-a-version")
        self.deploy("p", {"schema": "schema.rhype"}, {"schema.rhype": COVER})
        self.assertEqual(self.run_guard(), 1)

    # Manifest `schema` is a SOURCE path; the staged file is always _database/schema.rhype.

    def test_nested_source_path_without_cover_passes(self):
        self.deploy("p", {"engine": "rhypedb", "schema": "db/schema.rhype"}, {"schema.rhype": PLAIN})
        self.assertEqual(self.run_guard(), 0)

    def test_nested_source_path_with_cover_refuses(self):
        self.deploy("p", {"engine": "rhypedb", "schema": "db/schema.rhype"}, {"schema.rhype": COVER})
        self.assertEqual(self.run_guard(), 1)

    def test_renamed_source_file_scans_staged_schema(self):
        self.deploy("p", {"schema": "app.rhype"}, {"schema.rhype": PLAIN})
        self.assertEqual(self.run_guard(), 0)

    def test_cover_in_rules_refuses(self):
        self.deploy(
            "p",
            {"schema": "db/schema.rhype", "rules": "db/rules.rhype"},
            {"schema.rhype": PLAIN, "rules.rhype": "// @indexed(cover: x)\n"},
        )
        self.assertEqual(self.run_guard(), 1)

    def test_rollback_target_is_scanned(self):
        self.deploy("p", {"schema": "db/s.rhype"}, {"schema.rhype": PLAIN}, version="v2")
        self.deploy("p", {"schema": "db/s.rhype"}, {"schema.rhype": COVER}, version="v1")
        self.assertEqual(self.run_guard(), 1)

    def test_no_database_passes(self):
        self.deploy("p")
        self.assertEqual(self.run_guard(), 0)

    # Fail closed: a DB whose staged schema can't be read refuses with exit 2.

    def test_manifest_without_staged_schema_refuses(self):
        self.deploy("p", {"schema": "db/schema.rhype"}, {"rules.rhype": PLAIN})
        self.assertEqual(self.run_guard(), 2)

    def test_manifest_without_database_dir_refuses(self):
        self.deploy("p", {"schema": "schema.rhype"})
        self.assertEqual(self.run_guard(), 2)

    def test_unparseable_manifest_refuses(self):
        self.deploy("p", "{not json", {"schema.rhype": PLAIN})
        self.assertEqual(self.run_guard(), 2)

    def test_non_object_manifest_refuses(self):
        self.deploy("p", "[]", {"schema.rhype": PLAIN})
        self.assertEqual(self.run_guard(), 2)

    def test_operator_override_proceeds(self):
        self.deploy("p", {"schema": "db/schema.rhype"}, {"schema.rhype": COVER})
        self.assertEqual(self.run_guard("0.2.1", "--engine-reads-cover-false"), 0)


if __name__ == "__main__":
    unittest.main()
