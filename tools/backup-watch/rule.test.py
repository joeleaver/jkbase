#!/usr/bin/env python3
"""Tests of what counts in the journal and of rules B and C (watch.py), on lines of the server's own
and hostile ones.

  python3 tools/backup-watch/rule.test.py
"""
import glob
import json
import re
import unittest

from fakes import BEAT, E, FAILED, FORCED, HERE, LOOP, PANIC, USUAL, WEDGED, Case, awake, entry, framed, waking
import watch


class Reading(Case):
    def kind(self, line, **more):
        return watch.Lines(self.paths.proc).read(json.loads(entry(line, **more)))[1]

    def test_the_servers_own_lines(self):
        for line, kind in ((FAILED, "failed"), (FORCED, "forced"), (WEDGED, "forced"), (LOOP, "panic"), (PANIC, "panic"),
                           (BEAT, "beat")):
            self.assertEqual(self.kind(line), kind, line)
        lines = watch.Lines(self.paths.proc)
        self.assertEqual(lines.read(json.loads(waking("a-b.c_1", 5.5))), (5.5, "waking", "a-b.c_1"))
        self.assertEqual(lines.read(json.loads(awake("a-b.c_1", 6))), (6.0, "awake", "a-b.c_1"))
        self.assertEqual(lines.framed, 2)

    def test_words_in_a_tenants_text_are_nothing(self):
        plain = re.sub(E + r"\[\d*m", "", FAILED)
        for line in (
            plain,  # without the frame
            "app says: " + FAILED,
            framed("INFO", "stored", project="failed to wake project"),
            framed("INFO", "stored failed to wake project", project="p"),
            framed("ERROR", "failed to wake project x", project="p"),
            framed("ERROR", "build failed", error="background loop PANICKED; restarting"),
            framed("ERROR", "build failed", error=PANIC),
            framed("INFO", "failed to wake project", project="p"),  # not the level it has
            framed("ERROR", "failed to wake project", "tenant_app", project="p"),  # not the server's code
            framed("ERROR", f"failed: {E}[2mx failed to wake project", project="p"),
            "log: " + PANIC,
            "",
        ):
            self.assertIsNone(self.kind(line), repr(line))

    def test_a_project_is_only_a_plain_id(self):
        for p in ("a/../b", "$(x)", "x" * 200, "", "é", "a\x07"):
            self.assertIsNone(self.kind(framed("INFO", "VM awake", project=p)), p)

    def test_the_rest_of_a_line_journald_broke_is_nothing(self):
        # A NUL, or 48 KiB of padding, would let a tenant's text begin a line.
        for how in ("nul", "line-max"):
            lines = watch.Lines(self.paths.proc)
            for forged in (FAILED, PANIC):
                lines.read(json.loads(entry(framed("INFO", "x"), _LINE_BREAK=how)))
                self.assertIsNone(lines.read(json.loads(entry(forged)))[1])
            self.assertEqual(lines.read(json.loads(entry(FAILED)))[1], "failed")

    def test_a_panic_must_be_a_thread_of_the_server(self):
        for line in (PANIC.replace("77", "78"), PANIC.replace("tokio-runtime-worker", "main"),
                     PANIC.replace(" (77)", ""), PANIC.replace("77", "../../100/task/77")):
            self.assertIn(self.kind(line), ("doubt", None), line)
        self.assertEqual(self.kind(PANIC, pid=101), "doubt")
        self.assertEqual(self.kind(PANIC, pid="../100"), "doubt")
        self.assertEqual(self.kind(PANIC.replace("tokio-runtime-worker", "<unnamed>")), "panic")

    def test_every_message_is_still_in_the_servers_source(self):
        source = ""
        for f in glob.glob(HERE + "/../../crates/jkbase-*/src/**/*.rs", recursive=True):
            with open(f, encoding="utf-8") as r:
                source += r.read()
        for message in watch.MESSAGES:
            self.assertIn(f'"{message}"', source.replace('%reason, "', '"'))
        every = re.search(r"SIGN_OF_LIFE: Duration = Duration::from_secs\((\d+)\)", source)
        self.assertGreaterEqual(watch.BEAT_MAX, 3 * int(every[1]))

    def test_only_the_servers_own_process_is_read(self):
        # Root's, too: a tenant's program can take the server's name.
        self.assertLessEqual({"_SYSTEMD_UNIT=jkbase.service", "_COMM=jkbase-server", "_UID=0"}, set(watch.MATCH))


class Rule(unittest.TestCase):
    def judge(self, before=False, **now):
        return watch.judge({"wakes": 10, "wake": 1.0, "slow": 0.0, "failed": 0, "forced": 0, **now}, USUAL, before)

    def test_b(self):
        self.assertEqual(self.judge(failed=4), ("failed", False))
        self.assertEqual(self.judge(failed=3), (None, False))
        self.assertEqual(self.judge(forced=3), ("forced", False))
        self.assertEqual(self.judge(forced=2), (None, False))
        busy = {**USUAL, "failed": 40, "forced": 40}
        now = {"wakes": 0, "wake": 0, "slow": 0, "failed": 30, "forced": 30}
        self.assertEqual(watch.judge(now, busy, False)[0], None)
        self.assertEqual(watch.judge({**now, "failed": 31}, busy, False)[0], "failed")

    def test_c(self):
        for slow in ({"wake": 5.1}, {"slow": 0.3}):
            self.assertEqual(self.judge(**slow), (None, True))
            self.assertEqual(self.judge(True, **slow), ("slow", True))
            self.assertEqual(self.judge(True, wakes=7, **slow), (None, False))
        self.assertEqual(self.judge(True, wake=5.0, slow=0.25), (None, False))
        slow_always = {**USUAL, "wake": 4.0, "slow": 0.2}
        now = {"wakes": 9, "wake": 7.9, "slow": 0.39, "failed": 0, "forced": 0}
        self.assertEqual(watch.judge(now, slow_always, True), (None, False))

    def window(self, *events):
        w = watch.Window()
        for e in events:
            w.add(*e)
        return w

    def test_a_visit_is_measured_from_its_first_attempt(self):
        # A client that gives up and asks again every so many seconds, while the wake takes a minute.
        for every in (5, 15, 30):
            w = self.window(*((t, "waking", "a") for t in range(0, 60, every)), (61, "awake", "a"))
            self.assertEqual((w.sums()["wake"], w.sums()["slow"]), (61, 1), every)

    def test_an_abandoned_wake_is_not_the_next_visitors(self):
        for later in (100, 3000):
            w = self.window((0, "waking", "a"), (later, "waking", "a"), (later + 2, "awake", "a"))
            self.assertEqual(w.sums()["wake"], 2, later)
        # Nor what woke the app without a visit of its own (a UDP packet, say).
        self.assertEqual(self.window((0, "waking", "a"), (900, "awake", "a")).sums()["wakes"], 0)
        self.assertEqual(self.window((0, "waking", "a"), (200, "awake", "a")).sums()["wake"], 200)

    def test_a_refusal_ends_the_visit(self):
        for kind in ("failed", "refused"):
            w = self.window((0, "waking", "a"), (30, kind, "a"), (35, "waking", "a"), (36, "awake", "a"))
            self.assertEqual(w.sums()["wake"], 1, kind)

    def test_one_broken_app_is_not_the_platform(self):
        for kind in ("failed", "forced"):
            one = [(t, kind, "a") for t in range(50)] + [(t, kind, "a.db") for t in range(50)]
            self.assertEqual(self.judge(**self.window(*one).sums())[0], None)
            two = self.window(*one, (60, kind, "b"), (61, kind, "b"))
            self.assertEqual(self.judge(**two.sums())[0], kind)
            # Four apps once each are as good a reason.
            self.assertEqual(self.judge(**self.window(*((t, kind, f"p{t}") for t in range(4))).sums())[0], kind)
            # In a baseline of three hours the same app counts in each.
            w = self.window(*((h * 3600 + t, kind, "a") for h in range(3) for t in range(9)))
            self.assertEqual((w.sums(0)[kind], w.sums()[kind]), (6, 2))

    def test_an_hour_is_an_hour(self):
        w = watch.Window()
        for t, kind, p in ((10, "waking", "a"), (12, "awake", "a"), (90, "awake", "a"), (13, "awake", "b"),
                           (14, "failed", "a"), (15, "forced", "a"), (16, "waking", "c")):
            w.add(t, kind, p)
        self.assertEqual(w.sums(), {"wakes": 1, "wake": 2, "slow": 0, "failed": 1, "forced": 1})
        w.trim(17)
        self.assertEqual((w.sums()["wakes"], w.sums()["failed"], w.waking), (0, 0, {}))


if __name__ == "__main__":
    unittest.main()
