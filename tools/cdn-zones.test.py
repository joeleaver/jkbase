#!/usr/bin/env python3
"""tools/cdn-zones.py against a made-up Bunny on this machine. Nothing leaves it."""

import contextlib
import http.server
import importlib.util
import io
import json
import os
import re
import tempfile
import threading
import unittest
import unittest.mock

spec = importlib.util.spec_from_file_location(
    "cdn_zones", os.path.join(os.path.dirname(os.path.abspath(__file__)), "cdn-zones.py"))
cz = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cz)

ACCOUNT = "account-key-0123456789"
MADE = "bnyscpd_made-0123456789"


class Bunny:
    """Zone 7 is another project's. `wide`: the made key opens everything."""

    def __init__(self):
        self.zones = {7: {"Id": 7, "Name": "theirs", "MonthlyBandwidthLimit": 0}}
        self.keys, self.writes = {}, []
        self.balance, self.wide, self.lose, self.cap = 50.0, False, 0, None
        self.no_id = False

    def answer(self, method, path, key, body):
        path, _, query = path.partition("?")
        scope = next((k for k in self.keys.values() if key == MADE), None)
        if key != ACCOUNT and scope is None:
            return 401, None
        if method != "GET":
            self.writes.append((method, path, body))
        m = re.fullmatch(r"/pullzone/(\d+)", path)
        if m and method == "GET":
            if scope and not self.wide and m[1] not in scope["Resources"]["pullzone"]:
                return 403, None
            z = self.zones.get(int(m[1]))
            return (200, z) if z else (404, None)
        if scope and not self.wide:
            return 403, None
        if path == "/pullzone" and method == "GET":
            name = re.search(r"search=([^&]*)", query)[1]
            return 200, {"Items": [z for z in self.zones.values() if name in z["Name"]], "HasMoreItems": False}
        if path == "/pullzone":
            i = max(self.zones) + 1
            self.zones[i] = dict(body, Id=i, EdgeRules=[], Hostnames=[{"Value": "x", "IsSystemHostname": True}])
            if self.cap is not None:
                self.zones[i]["MonthlyBandwidthLimit"] = self.cap
            if self.lose:
                self.lose -= 1
                return None, None
            return 201, None if self.no_id else self.zones[i]
        if path == "/apikey/scoped" and method == "POST":
            self.keys["k1"] = body
            return 200, {"Id": "k1", "Key": MADE}
        if path == "/apikey/scoped/k1" and method == "DELETE":
            return (204, None) if self.keys.pop("k1", None) else (404, None)
        if path == "/apikey/scoped/k1" and self.keys:
            k = self.keys["k1"]
            res = {t: [{"Id": i, "Name": None} for i in v] for t, v in k["Resources"].items()}
            return 200, dict(k, Permissions=[p.lower() for p in k["Permissions"]], Resources=res)
        if path == "/billing":
            return 200, {"Balance": self.balance, "AutomaticPaymentFailureCount": 0}
        return 200, []


class Case(unittest.TestCase):
    def setUp(self):
        bunny = self.bunny = Bunny()

        class Handler(http.server.BaseHTTPRequestHandler):
            def do(self):
                n = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(n)) if n else None
                status, out = bunny.answer(self.command, self.path, self.headers["AccessKey"], body)
                if status is None:
                    self.close_connection = True
                    return
                raw = b"" if out is None else json.dumps(out).encode()
                self.send_response(status)
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            do_GET = do_POST = do_DELETE = do

            def log_message(self, *_):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self.server.serve_forever, args=(0.01,), daemon=True).start()
        self.dir = tempfile.TemporaryDirectory()
        self.key = self.file("account", ACCOUNT)
        self.record = os.path.join(self.dir.name, "r", "record.json")
        self.out = os.path.join(self.dir.name, "server-key")

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.dir.cleanup()

    def file(self, name, text, mode=0o600):
        path = os.path.join(self.dir.name, name)
        with open(path, "w") as f:
            f.write(text)
        os.chmod(path, mode)
        return path

    def run_it(self, *args):
        """(exit code, all that was printed). No key may be in it."""
        said = io.StringIO()
        with contextlib.redirect_stdout(said), contextlib.redirect_stderr(said):
            base = f"http://127.0.0.1:{self.server.server_port}"
            code = cz.main(["--account-key-file", self.key, "--record", self.record, *args], base)
        self.assertNotIn(ACCOUNT, said.getvalue())
        self.assertNotIn(MADE, said.getvalue())
        return code, said.getvalue()

    def make(self, n=2, *more):
        return self.run_it("make", "--count", str(n), "--origin-host", "origin.example.com", *more)

    def ours(self):
        with open(self.record) as f:
            return json.load(f)

    def test_dry_run_changes_nothing(self):
        self.assertEqual(self.make()[0], 0)
        self.assertFalse(os.path.exists(self.record))
        self.make(2, "--apply")
        self.bunny.writes.clear()
        self.assertEqual(self.run_it("key", "--out", self.out)[0], 0)
        self.assertEqual(self.bunny.writes, [])
        self.assertFalse(os.path.exists(self.out))

    def test_zones_are_made_with_their_cap_in_the_create_call(self):
        code, said = self.make(3, "--cap", "2GB", "--apply")
        self.assertEqual(code, 0, said)
        self.assertEqual(len(self.bunny.writes), 3)
        for method, path, body in self.bunny.writes:
            self.assertEqual((method, path), ("POST", "/pullzone"))
            self.assertEqual(body["MonthlyBandwidthLimit"], 2 * 10**9)
            self.assertNotIn("jkbase", body["Name"])
        self.assertEqual(len({b["Name"] for _, _, b in self.bunny.writes}), 3)
        self.assertEqual([z["id"] for z in self.ours()["zones"]], [8, 9, 10])

    def test_no_cap_or_a_strange_number_is_refused(self):
        for cap in ("0", "0GB", "5", "-1GB", "1.5TB"):
            with self.assertRaises(SystemExit):
                self.make(1, f"--cap={cap}", "--apply")
        for n in (0, -1, 51):
            self.assertEqual(self.make(n, "--apply")[0], 1)
        self.assertEqual(self.bunny.writes, [])

    def test_a_cap_that_wasnt_kept_stops_it(self):
        self.bunny.cap = 0
        code, said = self.make(2, "--apply")
        self.assertEqual(code, 1)
        self.assertIn("cap", said)
        self.assertEqual(len(self.bunny.writes), 1)
        self.assertEqual(cz.ids(self.ours()), [])

    def test_a_lost_answer_makes_no_second_zone(self):
        self.bunny.lose = 1
        self.assertEqual(self.make(1, "--apply")[0], 0)
        self.bunny.no_id = True
        self.assertEqual(self.make(1, "--apply")[0], 0)
        self.assertEqual(cz.ids(self.ours()), [8, 9])
        # Died after recording the name and creating the zone: the next run finds it.
        rec = self.ours()
        rec["zones"][1]["id"] = None
        cz.save(self.record, rec)
        self.assertEqual(self.make(1, "--apply")[0], 0)
        self.assertEqual(cz.ids(self.ours()), [8, 9, 10])
        self.assertEqual(len(self.bunny.zones), 4)

    def test_the_key_is_for_exactly_the_recorded_zones(self):
        self.make(2, "--apply")
        self.bunny.writes.clear()
        code, said = self.run_it("key", "--out", self.out, "--apply")
        self.assertEqual(code, 0, said)
        [(method, path, body)] = self.bunny.writes
        self.assertEqual((method, path), ("POST", "/apikey/scoped"))
        self.assertEqual(body["Resources"], {"pullzone": ["8", "9"]})
        self.assertFalse(body["GlobalAllow"])
        self.assertFalse({p for p in body["Permissions"]} & {"PullZone.Create", "PullZone.Delete"})
        self.assertTrue(cz.until(body["Expiry"]))
        self.assertEqual(cz.read_private(self.out), MADE)
        # Never over a file that is there.
        self.assertEqual(self.run_it("key", "--out", self.out, "--apply")[0], 1)
        self.assertEqual(cz.read_private(self.out), MADE)

    def test_a_key_for_no_zones_is_refused(self):
        code, said = self.run_it("key", "--out", self.out, "--apply")
        self.assertEqual((code, self.bunny.writes), (1, []))
        self.assertIn("refused", said)
        os.makedirs(os.path.dirname(self.record), exist_ok=True)
        for bad in ([0], [-1], ["*"], [8, 8], [True]):
            cz.save(self.record, {"zones": [{"id": i} for i in bad], "key": None})
            self.assertEqual(self.run_it("key", "--out", self.out, "--apply")[0], 1, bad)
        self.assertEqual(self.bunny.writes, [])

    def test_a_key_that_opens_more_is_deleted_again(self):
        self.make(1, "--apply")
        self.bunny.wide = True
        code, said = self.run_it("key", "--out", self.out, "--apply")
        self.assertEqual(code, 1)
        self.assertIn("must not open", said)
        self.assertEqual(self.bunny.keys, {})
        self.assertFalse(os.path.exists(self.out))
        # Nothing to try it on: not made at all.
        self.bunny.wide = False
        del self.bunny.zones[7]
        self.bunny.writes.clear()
        self.assertEqual(self.run_it("key", "--out", self.out, "--apply")[0], 1)
        self.assertEqual(self.bunny.writes, [])

    def test_nothing_is_ever_sent_to_change_a_zone(self):
        self.make(2, "--apply")
        self.run_it("key", "--out", self.out, "--apply")
        self.run_it("check")
        paths = {(m, p) for m, p, _ in self.bunny.writes}
        self.assertEqual(paths, {("POST", "/pullzone"), ("POST", "/apikey/scoped")})
        self.assertEqual(self.bunny.zones[7]["Name"], "theirs")

    def test_check_tells_what_needs_doing(self):
        code, said = self.run_it("check")
        self.assertEqual(code, 1)
        self.make(3, "--apply")
        self.run_it("key", "--out", self.out, "--apply")
        self.assertEqual(self.run_it("check"), (0, unittest.mock.ANY))
        for change, word in [
            (lambda b: b.zones[8].update(EdgeRules=[{}]), "zones are free"),
            (lambda b: b.zones[9].update(MonthlyBandwidthLimit=0), "NO monthly limit"),
            (lambda b: b.keys["k1"].update(Expiry="2020-01-01T00:00:00Z"), "runs out"),
            (lambda b: b.keys["k1"].update(Expiry=None), "never expires"),
            (lambda b: setattr(b, "balance", 3.0), "balance"),
        ]:
            change(self.bunny)
            code, said = self.run_it("check")
            self.assertEqual(code, 1)
            self.assertRegex(said, f"ALARM: .*{word}")
        self.make(1, "--apply")
        self.assertIn("after the server key", self.run_it("check")[1])

    def test_the_account_key_must_be_private(self):
        os.chmod(self.key, 0o640)
        self.assertEqual(self.make(1, "--apply")[0], 1)
        os.chmod(self.key, 0o600)
        link = os.path.join(self.dir.name, "link")
        os.symlink(self.key, link)
        self.key = link
        self.assertEqual(self.make(1, "--apply")[0], 1)
        self.assertEqual(self.bunny.writes, [])


if __name__ == "__main__":
    unittest.main()
