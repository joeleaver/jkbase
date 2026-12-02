"""tools/fetch-rhypedb-embed-assets.py: pinned fetch, verification, atomic swap — offline."""

import base64
import hashlib
import io
import json
import tempfile
import unittest
import zipfile
from pathlib import Path

from _load import TOOLS, load

fx = load("fetch-rhypedb-embed-assets.py")

ORT_MEMBER = "runtimes/linux-x64/native/libonnxruntime.so"
ORT_BYTES = b"\x7fELF fake onnxruntime"
MODEL_FILES = {"onnx/model_quantized.onnx": b"fake onnx", "tokenizer.json": b"{}"}
REV = "0123456789abcdef0123456789abcdef01234567"


def sha(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def fake_inputs():
    """(pins, {url: bytes}) for a tiny but complete asset set."""
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as z:
        z.writestr(ORT_MEMBER, ORT_BYTES)
        z.writestr("runtimes/win-x64/native/onnxruntime.dll", b"not ours")
    nupkg = buf.getvalue()
    pins = {
        "onnxruntime": {
            "version": "0.0.0",
            "url": "https://example.invalid/ort.nupkg",
            "sha256": sha(nupkg),
            "nuget_sha512_base64": base64.b64encode(hashlib.sha512(nupkg).digest()).decode(),
            "member": ORT_MEMBER,
            "member_sha256": sha(ORT_BYTES),
        },
        "models": [
            {
                "name": "tiny",
                "repo": "Org/tiny",
                "revision": REV,
                "files": {n: sha(b) for n, b in MODEL_FILES.items()},
            }
        ],
    }
    blobs = {pins["onnxruntime"]["url"]: nupkg}
    for n, b in MODEL_FILES.items():
        blobs[f"https://huggingface.co/Org/tiny/resolve/{REV}/{n}"] = b
    return pins, blobs


class Opener:
    def __init__(self, blobs):
        self.blobs, self.calls = blobs, []

    def __call__(self, url):
        self.calls.append(url)
        return io.BytesIO(self.blobs[url])


class FetchTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.out = Path(self.tmp.name) / "rhypedb-embed"
        self.pins, self.blobs = fake_inputs()

    def tearDown(self):
        self.tmp.cleanup()

    def test_fetch_lays_out_an_offline_hf_cache_and_is_idempotent(self):
        opener = Opener(self.blobs)
        self.assertTrue(fx.fetch(self.out, self.pins, opener))
        self.assertEqual(fx.verify(self.out, fx.expected_tree(self.pins)), [])
        self.assertEqual((self.out / "lib/libonnxruntime.so").read_bytes(), ORT_BYTES)
        model = self.out / "models/models--Org--tiny"
        self.assertEqual((model / "refs/main").read_bytes(), REV.encode())  # no newline
        self.assertEqual((model / f"snapshots/{REV}/tokenizer.json").read_bytes(), b"{}")
        self.assertEqual((self.out / "lib/libonnxruntime.so").stat().st_mode & 0o777, 0o644)
        self.assertEqual((model / "snapshots").stat().st_mode & 0o777, 0o755)
        n = len(opener.calls)
        self.assertFalse(fx.fetch(self.out, self.pins, opener))  # already pinned: no download
        self.assertEqual(len(opener.calls), n)

    def test_tampered_download_fails_and_keeps_the_old_tree(self):
        fx.fetch(self.out, self.pins, Opener(self.blobs))
        (self.out / "lib/libonnxruntime.so").write_bytes(b"drift")  # forces a re-fetch
        bad = dict(self.blobs)
        bad[f"https://huggingface.co/Org/tiny/resolve/{REV}/tokenizer.json"] = b"evil"
        with self.assertRaises(SystemExit) as cm:
            fx.fetch(self.out, self.pins, Opener(bad))
        self.assertIn("sha256", str(cm.exception))
        self.assertEqual((self.out / "lib/libonnxruntime.so").read_bytes(), b"drift")
        self.assertEqual([p.name for p in self.out.parent.iterdir()], ["rhypedb-embed"])  # no staging left

    def test_registry_sha512_is_enforced(self):
        self.pins["onnxruntime"]["nuget_sha512_base64"] = "AAAA"
        with self.assertRaises(SystemExit):
            fx.fetch(self.out, self.pins, Opener(self.blobs))
        self.assertFalse(self.out.exists())

    def test_non_https_is_refused(self):
        with self.assertRaises(SystemExit):
            fx.download(Opener({}), "http://example.invalid/x", self.out / "x", "0" * 64)

    def test_verify_reports_mismatch_missing_unexpected_and_symlinks(self):
        fx.fetch(self.out, self.pins, Opener(self.blobs))
        tree = fx.expected_tree(self.pins)
        snap = self.out / f"models/models--Org--tiny/snapshots/{REV}"
        (snap / "tokenizer.json").write_bytes(b"x")
        (snap / "onnx/model_quantized.onnx").unlink()
        (snap / "onnx/model_quantized.onnx").symlink_to("/etc/hostname")
        (self.out / "extra").write_bytes(b"")
        problems = "\n".join(fx.verify(self.out, tree))
        self.assertIn("tokenizer.json: sha256 mismatch", problems)
        self.assertIn("model_quantized.onnx: missing or not a regular file", problems)
        self.assertIn("extra: unexpected", problems)


class PinsTests(unittest.TestCase):
    """The committed pins, and that the agent, the bake and the pins agree on paths."""

    pins = json.loads((TOOLS / "rhypedb-embed-assets.json").read_text())

    def test_committed_pins_are_well_formed(self):
        hexes = [self.pins["onnxruntime"]["sha256"], self.pins["onnxruntime"]["member_sha256"]]
        self.assertTrue(self.pins["onnxruntime"]["url"].startswith("https://"))
        for m in self.pins["models"]:
            self.assertRegex(m["revision"], r"^[0-9a-f]{40}$")
            hexes += m["files"].values()
        for h in hexes:
            self.assertRegex(h, r"^[0-9a-f]{64}$")
        names = {m["name"] for m in self.pins["models"]}
        self.assertIn("all-MiniLM-L6-v2", names)  # the model the docs promise


if __name__ == "__main__":
    unittest.main()
