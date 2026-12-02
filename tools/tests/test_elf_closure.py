"""tools/check-elf-closure.py against real host ELFs, composed into throwaway image roots."""

import os
import shutil
import tempfile
import unittest
from pathlib import Path

from _load import load

ec = load("check-elf-closure.py")

HOST_LIB_DIRS = ("/lib/x86_64-linux-gnu", "/usr/lib/x86_64-linux-gnu", "/lib64", "/usr/lib64", "/usr/lib", "/lib")


def host_lib(name: str) -> Path:
    for d in HOST_LIB_DIRS:
        p = Path(d, name)
        if p.exists():
            return Path(os.path.realpath(p))
    raise unittest.SkipTest(f"host has no {name}")


TRUE = Path(shutil.which("true") or "/bin/true")


def make_image(root: Path, libs: dict[str, Path]):
    """A Wolfi-shaped root: libs in /usr/lib, /lib + /lib64 symlinked to it, /bin/true."""
    (root / "usr/lib").mkdir(parents=True)
    (root / "lib").symlink_to("usr/lib")
    (root / "lib64").symlink_to("usr/lib")
    (root / "bin").mkdir()
    shutil.copy(TRUE, root / "bin/true")
    for name, src in libs.items():
        shutil.copy(src, root / "usr/lib" / name)


class ClosureTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        info = ec.parse_elf(TRUE.read_bytes())
        if info.interp is None:
            self.skipTest("host `true` is static")
        self.interp = Path(info.interp).name
        self.libs = {self.interp: Path(os.path.realpath(info.interp)), "libc.so.6": host_lib("libc.so.6")}

    def tearDown(self):
        self.tmp.cleanup()

    def test_complete_closure_resolves_through_image_symlinks(self):
        make_image(self.root, self.libs)
        problems, loaded = ec.check([self.root], ["/bin/true"])
        self.assertEqual(problems, [])
        self.assertIn("/bin/true", loaded)
        self.assertTrue(any(p.endswith("libc.so.6") for p in loaded))

    def test_libc_defines_the_baseline_glibc_version(self):
        self.assertIn("GLIBC_2.2.5", ec.parse_elf(self.libs["libc.so.6"].read_bytes()).verdef)

    def test_missing_library_and_interpreter_are_reported(self):
        make_image(self.root, {})
        problems = "\n".join(ec.check([self.root], ["/bin/true"])[0])
        self.assertIn("needs libc.so.6, not found", problems)
        self.assertIn("interpreter", problems)

    def test_unsatisfied_symbol_version_is_reported(self):
        # A "libc.so.6" that is really libgcc_s defines GCC_* versions, not GLIBC_*: the version
        # check must catch it (the same failure as a binary built against a newer glibc than base).
        make_image(self.root, {self.interp: self.libs[self.interp], "libc.so.6": host_lib("libgcc_s.so.1")})
        problems = "\n".join(ec.check([self.root], ["/bin/true"])[0])
        self.assertRegex(problems, r"/bin/true: needs GLIBC_[0-9.]+ from libc\.so\.6")

    def test_upper_root_shadows_lower(self):
        lower = self.root / "lower"
        upper = self.root / "upper"
        make_image(lower, self.libs)
        (upper / "usr/lib").mkdir(parents=True)
        shutil.copy(self.libs["libc.so.6"], upper / "usr/lib/libc.so.6")
        problems, loaded = ec.check([upper, lower], ["/bin/true"])
        self.assertEqual(problems, [])
        self.assertEqual({p: n for p, n in loaded.items() if p.endswith("libc.so.6")}, {"/lib/libc.so.6": 0})

    def test_non_elf_target(self):
        make_image(self.root, self.libs)
        (self.root / "bin/script").write_text("#!/bin/sh\n")
        self.assertIn("not an ELF", "\n".join(ec.check([self.root], ["/bin/script"])[0]))

    def test_cli_exit_codes(self):
        make_image(self.root, self.libs)
        self.assertEqual(ec.main(["--root", str(self.root), "/bin/true"]), 0)
        self.assertEqual(ec.main(["--root", str(self.root), "/bin/nope"]), 1)


if __name__ == "__main__":
    unittest.main()
