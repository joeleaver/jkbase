#!/usr/bin/env python3
"""Tests of the watcher (watch.py): the rule on made-up journals, hostile ones included, and what it
asks for, pings and keeps to itself.

  python3 tools/backup-watch/watch.test.py
"""
import glob
import json
import os
import re
import stat
import subprocess
import sys
import time
import unittest

from fakes import HERE, URL, Case
import watch

E = "\x1b"


def framed(level, message, target="jkbase_server::wake_vm", **fields):
    """A line as the server writes it, colours and all."""
    colour = {"INFO": 32, "WARN": 33, "ERROR": 31, "DEBUG": 34}[level]
    said = "".join(f" {E}[3m{k}{E}[0m{E}[2m={E}[0m{v}" for k, v in fields.items())
    return (f"{E}[2m2026-01-01T00:00:00.123456Z{E}[0m {E}[{colour}m{level:>5}{E}[0m "
            f"{E}[2m{target}{E}[0m{E}[2m:{E}[0m {message}{said}")


def entry(line, t=1000.0, pid=100, **more):
    """As journalctl prints it: text with a colour in it is a list of bytes."""
    m = list(line.encode()) if E in line else line
    return json.dumps({"MESSAGE": m, "_PID": str(pid), "__REALTIME_TIMESTAMP": str(int(t * 1e6)),
                       "__CURSOR": f"s=a;i={int(t)}", **more}, ensure_ascii=False)


def waking(p, t):
    return entry(framed("INFO", "waking hibernated project", "jkbase_proxy", project=p, host="a.example"), t)


def awake(p, t):
    return entry(framed("INFO", "VM awake", project=p, ip="172.16.0.9", wake_outcome='"restored"'), t)


FAILED = framed("ERROR", "failed to wake project", "jkbase_proxy", project="p", error="no room")
FORCED = framed("ERROR", "hibernate failed, force-stopping", "jkbase_server::hibernate", project="p", error='"x"')
WEDGED = framed("WARN", "agent unreachable/wedged, force-stopping instead of hibernating", project="p")
LOOP = framed("ERROR", "background loop PANICKED; restarting", "jkbase_server::boot::supervise", task='"idle"', panic="x")
PANIC = "thread 'tokio-runtime-worker' (77) panicked at crates/x.rs:1:2:"
USUAL = {"wakes": 100, "wake": 1.0, "slow": 0.01, "failed": 2, "forced": 1, "hours": 4.0}


class Reading(Case):
    def kind(self, line, **more):
        return watch.Lines(self.paths.proc).read(json.loads(entry(line, **more)))[1]

    def test_the_servers_own_lines(self):
        for line, kind in ((FAILED, "failed"), (FORCED, "forced"), (WEDGED, "forced"), (LOOP, "panic"), (PANIC, "panic")):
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
            lines.read(json.loads(entry(framed("INFO", "x"), _LINE_BREAK=how)))
            for forged in (FAILED, PANIC):
                lines.cut = True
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
            self.assertIn(f'"{message}"', source)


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

    def test_the_last_attempt_counts_and_an_hour_is_an_hour(self):
        w = watch.Window()
        for t, kind, p in ((0, "waking", "a"), (10, "waking", "a"), (12, "awake", "a"), (90, "awake", "a"), (13, "awake", "b"),
                           (14, "failed", "a"), (15, "forced", "a"), (16, "waking", "c")):
            w.add(t, kind, p)
        self.assertEqual(w.sums(), {"wakes": 1, "wake": 2, "slow": 0, "failed": 1, "forced": 1})
        w.trim(17)
        self.assertEqual((w.sums()["wakes"], w.sums()["failed"], w.waking), (0, 0, {}))


class Watching(Case):
    def setUp(self):
        super().setUp()
        self.put(self.paths.watch + "/base.json", json.dumps(USUAL))
        self.credentials = self.root + "/cred"
        os.mkdir(self.credentials)
        self.put(self.credentials + "/alarm-url", URL + "\n")
        self.clock = time.time()
        self.patch(watch.time, "time", lambda: self.clock)
        self.w = self.watcher()

    def watcher(self):
        w = watch.Watcher(self.paths, "1700000000", self.credentials)
        w.following = lambda: True
        return w

    def tick(self, minutes=1):
        """That many looks, a minute apart; the request there is after them, if any."""
        for _ in range(minutes):
            self.clock += 60
            self.assertTrue(self.w.tick())
        try:
            with open(self.paths.request, encoding="ascii") as f:
                return f.read().strip()
        except FileNotFoundError:
            return None

    def pings(self):
        try:
            with open(self.root + "/pings", encoding="ascii") as f:
                return f.read().count("--\n")
        except FileNotFoundError:
            return 0

    def restarted(self, count=0):
        s = self.sys()["props"]
        n = int(s["InvocationID"][3:]) + 1
        self.set(props={"InvocationID": f"inv{n}", "NRestarts": str(count), "MainPID": str(n)})

    def feed(self, *lines):
        for x in lines:
            self.w.take_line(x)

    # --- rule A ---

    def test_three_misses(self):
        self.tick()
        self.set(health=7)
        self.assertIsNone(self.tick(2))
        self.set(health=0)
        self.tick()
        self.set(health=28)
        self.assertIsNone(self.tick(2))
        self.assertEqual(self.tick(), "api")

    def test_a_probe_that_could_not_be_made_is_no_miss(self):
        self.tick()
        self.set(health=2)
        self.assertIsNone(self.tick(10))
        self.assertEqual(self.pings(), 1)

    def test_a_crash(self):
        self.tick()
        self.restarted(1)
        self.assertEqual(self.tick(), "restart")

    def test_a_crash_after_a_restart_by_hand_between_two_looks(self):
        self.set(props={"NRestarts": "3"})
        self.tick()
        self.restarted(1)
        self.assertEqual(self.tick(), "restart")

    def test_a_crash_while_the_watcher_was_down(self):
        self.tick()
        self.restarted(1)
        self.w = self.watcher()
        self.assertEqual(self.tick(), "restart")

    def test_a_planned_restart(self):
        self.tick()
        self.feed(*[entry(FAILED, self.clock)] * 9)
        self.set(props={"ActiveState": "deactivating"}, health=7)
        self.assertIsNone(self.tick(4))
        self.set(props={"ActiveState": "active"})
        self.restarted()
        # The API may take as long as a deploy waits for it; and what was before is forgotten.
        self.assertIsNone(self.tick(9))
        self.set(health=0)
        self.assertIsNone(self.tick(15))
        # From here on as before.
        self.set(health=7)
        self.assertEqual(self.tick(3), "api")

    def test_an_api_that_never_comes_back_after_a_planned_restart(self):
        self.tick()
        self.restarted()
        self.set(health=7)
        self.assertIsNone(self.tick(10))
        self.assertEqual(self.tick(3), "api")

    def test_a_stop_by_hand(self):
        self.tick()
        pings = self.pings()
        self.set(props={"ActiveState": "inactive", "InvocationID": ""}, health=7)
        self.assertIsNone(self.tick(30))
        self.assertEqual(self.pings(), pings)

    def test_a_panic(self):
        for line in (PANIC, LOOP):
            self.tick()
            self.feed(entry(line, self.clock))
            self.assertTrue(self.w.poke.is_set())
            self.assertEqual(self.tick(), "panic")
            os.unlink(self.paths.request)
            self.w = self.watcher()

    def test_a_forged_panic_stops_the_pings_and_nothing_else(self):
        self.tick()
        pings = self.pings()
        self.feed(entry(PANIC.replace("77", "123")))
        self.assertIsNone(self.tick(30))
        self.w = self.watcher()  # nor is it forgotten
        self.assertIsNone(self.tick(30))
        self.assertEqual(self.pings(), pings)

    # --- rules B and C ---

    def test_failed_wakes(self):
        self.tick()
        self.feed(*[entry(FAILED, self.clock)] * 4)
        self.assertEqual(self.tick(10), "failed")

    def test_old_ones_do_not_count(self):
        self.tick()
        self.feed(*[entry(FAILED, self.clock - 3600)] * 9, *[entry(FAILED, self.clock)] * 3)
        self.assertIsNone(self.tick(11))

    def slow_hour(self):
        for i in range(9):
            self.feed(waking(f"p{i}", self.clock), awake(f"p{i}", self.clock + 6))

    def test_slow_twice(self):
        self.tick()
        self.slow_hour()
        self.assertIsNone(self.tick(10))
        self.assertIsNone(self.tick(10))
        self.assertEqual(self.tick(10), "slow")

    def test_slow_with_a_better_look_in_between(self):
        self.tick()
        for _ in range(3):
            self.slow_hour()
            self.assertIsNone(self.tick(11))
            for i in range(20):
                self.feed(waking(f"q{i}", self.clock), awake(f"q{i}", self.clock + 1))
            self.assertIsNone(self.tick(65))

    # --- rule D ---

    def sites(self, **codes):
        self.set(sites={k + ".example": v for k, v in codes.items()})

    def test_a_site_that_answered_and_no_longer_does(self):
        hosts, waits = ["a.example", "b.example", "c.example"], []
        self.sites(a="200", b="404", c="503")
        self.tick()
        self.assertTrue(self.w.visit(hosts, waits.append))
        self.assertEqual(self.w.answered, ["a.example", "b.example"])
        self.w.visit(hosts, waits.append)
        self.assertEqual((waits, self.w.sites_down), ([], None))
        # Once is nothing.
        self.sites(a="000", b="200")
        self.w.visit(hosts, lambda s: (waits.append(s), self.sites(a="200", b="200")))
        self.assertEqual(waits, [watch.AGAIN])
        self.assertIsNone(self.tick())
        self.sites(a="200", b="502")
        self.w.visit(hosts, waits.append)
        self.assertEqual(self.tick(), "site")

    def test_a_restart_in_between_is_no_fault_of_the_site(self):
        self.sites(a="200")
        self.tick()
        self.w.visit(["a.example"], lambda _: None)
        self.sites()
        self.w.visit(["a.example"], lambda _: self.restarted())
        self.assertIsNone(self.tick(2))
        # Nor if the watcher has seen the restart by the time the site fails again.
        self.w.visit(["a.example"], lambda _: (self.restarted(), self.tick()))
        self.assertIsNotNone(self.w.sites_down)
        self.assertIsNone(self.tick(2))
        self.w.answered = None
        self.patch(watch, "answers", lambda _: self.w.take_anew(None))
        self.assertFalse(self.w.visit(["a.example"], None))
        self.assertIsNone(self.w.answered)

    def test_a_visit_goes_to_this_machine_by_name(self):
        self.sites(a="200")
        self.assertTrue(watch.answers("a.example"))
        call = json.loads(self.calls().splitlines()[-1])
        self.assertIn("::127.0.0.1:443", call)
        self.assertIn("120", call)

    # --- asking ---

    def test_it_asks_once_and_then_keeps_still(self):
        self.tick()
        pings = self.pings()
        self.restarted(1)
        self.assertEqual(self.tick(), "restart")
        self.latch("firing 1700000000 restart -\n")
        os.unlink(self.paths.request)
        self.assertIsNone(self.tick(30))
        self.assertEqual(self.pings(), pings)
        self.latch("done 1700000000 restart -\n")
        self.assertFalse(self.w.tick())

    def test_put_aside_for_a_deploy_it_judges_anew(self):
        self.tick()
        self.restarted(1)
        self.assertEqual(self.tick(), "restart")
        os.unlink(self.paths.request)  # what off.py does after a deploy
        self.assertIsNone(self.tick(5))
        self.restarted(2)
        self.assertEqual(self.tick(), "restart")

    def test_it_ends_when_not_armed(self):
        for text in ("disarmed 1700000000 - -\n", "armed 1700000001 - -\n", "refused 1700000000 api program\n"):
            self.latch(text)
            self.assertFalse(self.w.tick())
        self.patch(watch, "Paths", lambda: self.paths)
        self.latch("disarmed 1700000000 - -\n")
        self.assertEqual(watch.main(["run"]), 0)

    # --- the alarm ---

    def test_a_ping_every_ten_minutes_while_all_is_well(self):
        self.tick(31)
        self.assertEqual(self.pings(), 4)

    def test_no_ping_when_it_can_not_judge(self):
        def blind(**kw):
            for k, v in kw.items():
                setattr(self.w, k, v)

        for how in (lambda: self.set(dead=True), lambda: self.set(path="failed"), lambda: self.latch("x"),
                    lambda: blind(following=lambda: False), lambda: blind(sites_ok=False), lambda: blind(base=None)):
            how()
            self.assertIsNone(self.tick(15))
            self.assertEqual(self.pings(), 0)
            self.set(dead=False, path="active")
            self.latch("armed 1700000000 - -\n")
            self.w = self.watcher()

    def test_pings_that_fail_stop_nothing(self):
        self.set(ping=7)
        self.assertIsNone(self.tick(40))
        self.assertEqual(self.pings(), 40)
        self.assertEqual(sum("ping" in s for s in self.said), 1)

    def test_the_address_is_nowhere(self):
        self.set(ping=7)
        self.tick(12)
        self.put(self.credentials + "/alarm-url", URL + '"\noutput = "/x\n')
        pings = self.pings()
        self.tick(12)
        self.assertEqual(self.pings(), pings, "an address that would be more to curl than an address")
        with open(self.root + "/pings", encoding="ascii") as f:
            self.assertIn(URL, f.read())
        with open(self.paths.watch + "/state.json", encoding="ascii") as f:
            kept = f.read()
        self.assertNotIn("5ecret", self.calls() + "".join(self.said) + kept)

    def test_no_line_of_the_journal_gets_anywhere(self):
        evil = "zz9; $(touch x)"
        self.tick()
        self.feed(entry(framed("ERROR", "failed to wake project", "jkbase_proxy", project="p", error=evil), self.clock),
                  entry(evil, self.clock), waking("zz9", self.clock))
        self.tick(11)
        self.assertNotIn("zz9", self.calls() + "".join(self.said))

    # --- the whole program ---

    def test_it_follows_the_journal(self):
        self.put(self.root + "/journal", entry(FAILED, self.clock) + "\n" + "no json\n" + awake("p", self.clock) + "\n")
        self.w.follower = None

        class Done(Exception):
            pass

        def sleep(_):
            raise Done

        self.patch(watch.time, "sleep", sleep)
        with self.assertRaises(Done):
            self.w.follow()
        self.assertEqual(self.w.window.sums()["failed"], 1)
        self.assertTrue(self.w.doubt)
        self.assertEqual(self.w.cursor, f"s=a;i={int(self.clock)}")
        call = json.loads(self.calls().splitlines()[0])
        self.assertTrue({"--follow", "--no-tail", "_COMM=jkbase-server", "_SYSTEMD_UNIT=jkbase.service"} <= set(call))
        # Again from where it was; never from longer ago than counts.
        self.assertIn(f"--after-cursor={self.w.cursor}", self.w.follow_command())
        self.clock += 9 * 3600
        self.assertIn(f"--since=@{int(self.clock) - 3600}", self.w.follow_command())

    def test_the_program_from_arming_to_the_request(self):
        os.makedirs(self.root + "/lib")
        with open(HERE + "/watch.py", encoding="utf-8") as f:
            code = f.read()
        self.put(self.root + "/lib/watch.py", code.replace("TICK = 60 ", "TICK = 0.1 ").replace("Paths()", f"Paths({self.root!r})"))
        with open(HERE + "/common.py", encoding="utf-8") as f:
            self.put(self.root + "/lib/common.py", f.read())
        self.put(self.credentials + "/sites", "a.example\n")
        self.sites(a="200")
        p = subprocess.Popen([sys.executable, "-I", self.root + "/lib/watch.py", "run"], stderr=subprocess.PIPE, text=True,
                             env={**os.environ, "CREDENTIALS_DIRECTORY": self.credentials})
        try:
            for line in p.stderr:
                if "1 of 1 sites" in line:
                    break
            self.set(health=7)
            for line in p.stderr:
                if "STOP" in line:
                    break
            with open(self.paths.request, encoding="ascii") as f:
                self.assertEqual(f.read(), "api\n")
            self.assertEqual(stat.S_IMODE(os.stat(self.paths.watch + "/state.json").st_mode), 0o600)
            self.latch("done 1700000000 api -\n")
            self.assertEqual(p.wait(20), 0)
        finally:
            p.kill()
            p.communicate()

    # --- the baseline ---

    def test_baseline(self):
        t = int(self.clock) - 7200
        self.put(self.root + "/journal", "\n".join([
            waking("p", t + 5), awake("p", t + 7), entry("tenant\u2028text", t + 8), entry(FAILED, t + 9)]) + "\n")
        self.patch(watch, "CHUNK", 7200)
        watch.print = lambda _: None
        self.addCleanup(delattr, watch, "print")
        self.assertEqual(watch.baseline(self.paths, t, t + 7200, 0), 0)
        with open(self.paths.watch + "/base.json", encoding="ascii") as f:
            base = json.load(f)
        self.assertEqual((base["wakes"], base["wake"], base["failed"], base["hours"]), (1, 2, 1, 2))
        self.assertEqual(watch.baseline(self.paths, t, t + 60, 0), 2)
        self.assertEqual(watch.baseline(self.paths, t, t + 72000, 0), 2)
        self.put(self.root + "/journal", entry("no frame") + "\n")
        self.assertEqual(watch.baseline(self.paths, t, t + 7200, 0), 3)

    def test_ready(self):
        self.assertEqual(watch.ready(self.paths), 5)
        self.put(self.root + "/journal", entry("x") + "\n")
        self.assertEqual(watch.ready(self.paths), 0)
        self.set(health=7)
        self.assertEqual(watch.ready(self.paths), 4)
        os.unlink(self.paths.watch + "/base.json")
        self.assertEqual(watch.ready(self.paths), 3)


if __name__ == "__main__":
    unittest.main()
