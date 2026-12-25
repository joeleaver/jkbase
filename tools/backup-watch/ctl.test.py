#!/usr/bin/env python3
"""Tests of the command (ctl.py), on a made-up server. As an ordinary user.

  python3 tools/backup-watch/ctl.test.py
"""
import errno
import json
import os
import signal
import threading
import time
import unittest

from fakes import CONF, URL, Case
import common
import ctl
import off


OWN_WORD = ctl.own_word


def send(*signals):
    """Real ones, all there before the first is dealt with: what the end of a login session does."""
    signal.pthread_sigmask(signal.SIG_BLOCK, signals)
    for s in signals:
        os.kill(os.getpid(), s)
    signal.pthread_sigmask(signal.SIG_UNBLOCK, signals)


class Killed(BaseException):
    """As SIGKILL: nothing of `arm` runs after it."""


class Command(Case):
    def setUp(self):
        super().setUp()
        self.latch("disarmed 0 - -\n")
        self.put(self.paths.etc + "/alarm-url", URL + "\n", 0o600)
        self.put(self.paths.etc + "/sites", "# ours\na.example\n", 0o600)
        self.put(self.paths.resolv, "nameserver 127.0.0.53\nnameserver 192.0.2.53\n")
        self.ready = 0
        self.patch(ctl, "as_watcher", lambda *a, **kw: self.ready)
        self.patch(ctl.socket, "getaddrinfo", lambda *a, **kw: [(0, 0, 0, "", ("203.0.113.9", 443))])
        for s in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
            self.addCleanup(signal.signal, s, signal.getsignal(s))
        # The watcher that systemd starts, and what it says of itself.
        self.state, self.fails, real = {"follows": True}, None, ctl.systemctl
        self.patch(ctl, "FOLLOW_WAIT", 0.01)

        def systemctl(*args):
            if self.fails and self.fails == args[0]:
                raise ctl.Refused("systemctl failed")
            real(*args)
            if args[0] == "enable" and ctl.WATCH_UNIT in args:
                self.put(self.paths.watch + "/state.json", json.dumps({"arming": self.latch().split()[1], **self.state}))

        self.patch(ctl, "systemctl", systemctl)
        self.printed = []
        ctl.print = self.printed.append
        self.addCleanup(delattr, ctl, "print")

    def test_arm_and_disarm(self):
        self.put(self.paths.request, "api\n")  # an old wish isn't this arming's
        ctl.arm(self.paths)
        self.assertRegex(self.latch(), r"^armed \d{10} - -\n$")
        self.assertFalse(os.path.exists(self.paths.request))
        with open(self.paths.watch_dropin, encoding="ascii") as f:
            text = f.read()
        self.assertIn("IPAddressAllow=192.0.2.53\nIPAddressAllow=203.0.113.9\n", text)
        self.assertNotIn("alarm.example", text)
        ctl.status(self.paths)
        ctl.disarm(self.paths)
        self.assertRegex(self.latch(), r"^disarmed \d{10} - -\n$")
        self.assertFalse(os.path.exists(self.paths.watch_dropin))
        self.assertNotIn("5ecret", self.calls() + "".join(self.printed + self.said))

    def refused(self, why):
        latch = self.latch()
        with self.assertRaisesRegex(ctl.Refused, why) as e:
            ctl.arm(self.paths)
        self.assertNotIn("5ecret", str(e.exception))
        self.assertEqual(self.latch(), latch)
        self.assertNotIn("enable", self.calls())

    def test_arm_refuses_what_could_not_work(self):
        self.ready = 3
        self.refused("no baseline")
        self.ready = 4
        self.refused("API")
        self.ready = 0
        self.put(self.paths.backup_conf, CONF + "LimitNOFILE=1\n")
        self.refused("holds more")
        self.put(self.paths.backup_conf, CONF)
        self.ready = 6
        self.refused("no sign of life")
        self.ready = 0
        self.set(env="JKBASE_SLOW_TIER_CONFIG=/t")
        self.refused("slow tier is configured")
        self.set(env="")
        self.put(self.paths.dropins + "/50-x.conf", "[Service]\nEnvironment=JKBASE_BACKUP_CONFIG=/y\n")
        self.refused("somewhere else")
        os.unlink(self.paths.dropins + "/50-x.conf")
        self.put(self.root + "/jkbase-server.new", "a build")
        os.rename(self.root + "/jkbase-server", self.root + "/old")
        os.rename(self.root + "/jkbase-server.new", self.root + "/jkbase-server")
        os.unlink(self.paths.proc + "/100/exe")
        os.symlink(self.root + "/old", self.paths.proc + "/100/exe")
        self.refused("program on disk")
        os.rename(self.root + "/old", self.root + "/jkbase-server")
        os.unlink(self.paths.proc + "/100/exe")
        os.symlink(self.root + "/jkbase-server", self.paths.proc + "/100/exe")
        self.put(self.paths.etc + "/sites", "a.example\n-K /etc/passwd\n")
        self.refused("host names")
        self.put(self.paths.etc + "/sites", "")
        self.put(self.paths.proc + "/100/environ", "A=1\0")
        self.refused("aren't on")

    def nothing_armed(self):
        self.assertRegex(self.latch(), "^disarmed ")
        self.assertFalse(os.path.exists(self.paths.watch_dropin))
        self.assertIn('"disable", "--now", "jkbase-backup-off.path", "jkbase-backup-watch.service"', self.calls())
        os.unlink(self.root + "/calls")

    def not_armed(self, why):
        with self.assertRaisesRegex(ctl.Refused, why):
            ctl.arm(self.paths)
        self.nothing_armed()

    def test_arm_leaves_nothing_armed_if_the_watcher_gets_no_journal(self):
        for state in ({"follows": False}, {}, {"follows": "yes"}, {"follows": True, "arming": "1"}):
            self.state = state
            self.not_armed("journal doesn't get to the running watcher.*Nothing is armed")
        self.state = {"follows": True}
        ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^armed ")

    def at(self, step, then):
        """`then` happens while the units are being stopped, or while `arm` waits for the watcher."""
        def run(argv, *a, **kw):
            if step == "stop" and argv[:2] == ["systemctl", "stop"]:
                then()
            return common.run(argv, *a, **kw)

        def own_word(*a):
            if step == "wait":
                then()
            return OWN_WORD(*a)

        self.patch(ctl, "run", run)
        self.patch(ctl, "own_word", own_word)
        self.patch(ctl, "FOLLOW_WAIT", 5)

    def test_signals_leave_nothing_armed(self):
        hup, term, int_ = signal.SIGHUP, signal.SIGTERM, signal.SIGINT
        for step in ("stop", "wait"):
            for sent in ((hup,), (term,), (int_,), (term, hup), (hup, term), (int_, term)):
                for s in (hup, term, int_):
                    signal.signal(s, signal.default_int_handler)
                with self.subTest(step=step, sent=sent):
                    self.at(step, lambda sent=sent: send(*sent))
                    try:
                        self.not_armed("interrupted.*Nothing is armed")
                    except KeyboardInterrupt:
                        self.fail("not undone")

    def test_told_to_outlive_a_lost_connection_it_does(self):
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        self.at("stop", lambda: os.kill(os.getpid(), signal.SIGHUP))
        ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^armed ")

    def every_step(self, error):
        """`arm`, ended by `error` at its first change, then at its second, and so on until none is left."""
        real = {(m, n): getattr(m, n) for m, n in ((off, "write"), (off, "clear"), (ctl, "systemctl"), (ctl, "await_journal"))}
        for last in range(1, 50):
            steps = []

            def step(do, *a, last=last, steps=steps):
                steps.append(1)
                if len(steps) == last:
                    raise error
                return do(*a)

            for (m, n), do in real.items():
                setattr(m, n, lambda *a, do=do: step(do, *a))
            self.latch("done 1700000000 api -\n")
            try:
                ctl.arm(self.paths)
            except (ctl.Refused, Killed) as e:
                yield e
            else:
                self.assertGreater(last, 6)
                self.assertRegex(self.latch(), "^armed ")
                return
            finally:
                for (m, n), do in real.items():
                    setattr(m, n, do)

    def test_killed_at_any_step_it_has_armed_nothing(self):
        for _ in self.every_step(Killed()):
            self.assertRegex(self.latch(), "^(arming|done) ")
            ctl.status(self.paths)
            # What the watcher's user asks for now is nothing, and arming again needs no clearing up.
            self.put(self.paths.request, "api\n")
            self.assertEqual(off.switch_off(self.paths), 0)
            self.assertEqual(self.sys()["restarts"], 0)
            ctl.arm(self.paths)
            self.assertRegex(self.latch(), "^armed ")

    def test_failed_at_any_step_it_is_undone(self):
        for e in self.every_step(OSError(errno.ENOSPC, "No space left on device")):
            self.assertRegex(str(e), "No space left.*Nothing is armed$")
            self.assertRegex(self.latch(), "^(disarmed|done) ")
            self.assertFalse(os.path.exists(self.paths.watch_dropin))
            self.assertIn('"disable"', self.calls())

    def full_disk(self, room=0):
        """No file can be written any more, after `room` of them."""
        real, left = off.write, [room]

        def write(*a):
            left[0] -= 1
            if left[0] < 0:
                raise OSError(errno.ENOSPC, "No space left on device")
            real(*a)

        self.patch(off, "write", write)

    def test_arm_on_a_disk_that_fills_up(self):
        self.full_disk(room=1)  # nor can the undoing write
        with self.assertRaisesRegex(ctl.Refused, "No space left.*Nothing is armed$"):
            ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^arming ")
        self.assertIn('"disable"', self.calls())

    def test_arm_says_what_it_could_not_undo(self):
        self.state, self.fails = {}, "disable"
        with self.assertRaisesRegex(ctl.Refused, "Nothing is armed, but not all was cleared away: systemctl failed"):
            ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^disarmed ")

    def test_an_arming_that_was_made_and_then_failed_is_left_whole(self):
        real = off.sync_dir

        def sync_dir(path):
            if self.latch().startswith("armed"):
                raise OSError(errno.EIO, "Input/output error")
            real(path)

        self.patch(off, "sync_dir", sync_dir)
        with self.assertRaisesRegex(ctl.Refused, "the latch says armed, and the units run"):
            ctl.arm(self.paths)
        self.assertNotIn('"disable"', self.calls())

    def test_arm_leaves_an_earlier_arming_alone(self):
        for asked in (False, True):
            for state in ("armed 1700000000 - -\n", "armed 1700000000 api inv100\n"):
                self.latch(state)
                if asked:
                    self.put(self.paths.request, "api\n")
                self.refused("armed already.*disarm` first")
                self.assertEqual(os.path.exists(self.paths.request), asked)
                self.assertEqual(self.calls(), "")

    def test_a_switch_off_asked_for_is_never_taken_back(self):
        for state in ("armed 1700000000 api inv100\n", "firing 1700000000 api -\n"):
            for sent in ((), (signal.SIGTERM, signal.SIGHUP)):
                def lands(state=state, sent=sent):
                    self.latch(state)
                    send(*sent)

                self.latch("armed 1700000000 - -\n")
                self.at("stop", lands)
                with self.assertRaises(ctl.Refused):
                    ctl.arm(self.paths)
                self.assertIn(self.latch(), ("armed 1700000000 - -\n", state))
                self.assertNotIn('"stop"', self.calls())
                self.assertNotIn('"disable"', self.calls())

    def test_a_switch_off_that_comes_during_the_checks_stands(self):
        for state in ("armed 1700000000 api inv100\n", "firing 1700000000 api -\n"):
            self.latch("disarmed 0 - -\n")
            self.patch(ctl, "as_watcher", lambda *a, state=state, **kw: self.latch(state) and 0)
            with self.assertRaisesRegex(ctl.Refused, "Yet the latch says"):
                ctl.arm(self.paths)
            self.assertEqual(self.latch(), state)
            self.assertNotIn('"stop"', self.calls())
            self.assertNotIn('"disable"', self.calls())

    def test_a_lost_terminal_does_not_end_the_undoing(self):
        ran, before = {}, ctl.systemctl

        def systemctl(*args):
            ran.setdefault(args[0], {signal.getsignal(s) for s in ctl.SIGNALS})
            before(*args)

        self.patch(ctl, "systemctl", systemctl)
        self.fails = "enable"
        self.not_armed("systemctl failed.*Nothing is armed")
        self.assertEqual(ran["disable"], {signal.SIG_IGN})  # which the systemctl it starts inherits

    def test_a_person_may_disarm_while_it_arms(self):
        for step in ("stop", "wait"):
            others = []

            def disarm(others=others):
                if not others:
                    others.append(threading.Thread(target=ctl.disarm, args=(self.paths,)))
                    others[0].start()
                    while not self.latch().startswith("disarmed"):
                        time.sleep(0.01)
                return {}

            self.at(step, disarm)
            self.not_armed("disarmed meanwhile.*Nothing is armed")
            others[0].join(20)
            self.assertFalse(others[0].is_alive())
            self.assertEqual(self.printed[-1], "disarmed")

    def test_a_disarm_during_the_checks_has_the_last_word(self):
        other = threading.Thread(target=ctl.disarm, args=(self.paths,))

        def ready(*_):
            other.start()
            while not any("waiting for" in x for x in self.printed):
                time.sleep(0.01)
            return 0

        self.patch(ctl, "as_watcher", ready)
        ctl.arm(self.paths)
        other.join(20)
        self.nothing_armed()

    def test_one_arm_at_a_time(self):
        with ctl.alone(self.paths):
            self.refused("another `arm`")
        ctl.arm(self.paths)

    def test_disarm_on_a_full_disk(self):
        for state in ("armed 1700000000 - -\n", "armed 1700000000 api inv100\n"):
            self.latch(state)
            self.full_disk()
            ctl.disarm(self.paths)
            self.assertFalse(os.path.exists(self.paths.latch))
            self.assertIn('"disable"', self.calls())
            # A switch-off that still waits for a deploy then finds nothing armed.
            self.put(self.paths.request, "api\n")
            self.assertEqual(off.switch_off(self.paths), 0)
            self.assertEqual(self.sys()["restarts"], 0)

    def test_arm_wants_the_address_kept_secret(self):
        os.chmod(self.paths.etc + "/alarm-url", 0o640)
        self.refused("0600")
        self.put(self.paths.etc + "/alarm-url", "http://x/5ecret", 0o600)
        self.refused("no https address")
        self.put(self.paths.etc + "/alarm-url", 'https://x/5ecret"\noutput = "/etc/x', 0o600)
        self.refused("no https address")
        os.unlink(self.paths.etc + "/alarm-url")
        self.refused("can't be read")

    def test_neither_touches_a_switch_off_at_work(self):
        for state in ("firing 1700000000 api -\n", "restarting 1700000000 api inv100\n"):
            self.latch(state)
            self.refused("at work")
            with self.assertRaisesRegex(ctl.Refused, "at work"):
                ctl.disarm(self.paths)
            self.assertEqual(self.latch(), state)

    def test_status_prints_no_text_of_the_watchers(self):
        self.latch("armed 1700000000 - -\n")
        evil = '{"arming": "1700000000", "hour": {"wakes": "\\u001b[2Jx"}, "last_ping": "\\u001b[2J", "hours": 1}'
        for name in ("state", "base"):
            self.put(f"{self.paths.watch}/{name}.json", evil)
        ctl.status(self.paths)
        self.assertNotIn("\x1b", "".join(self.printed))
        self.assertEqual(sum("nothing readable" in x for x in self.printed), 2)

    def test_status_says_what_became_of_it_since_the_arming(self):
        def says():
            self.printed.clear()
            ctl.status(self.paths)
            return "\n".join(self.printed)

        self.latch("armed 1700000000 - -\n")
        self.assertIn("could be made now", says())
        self.put(self.root + "/jkbase-server.new", "a build")
        os.unlink(self.paths.proc + "/100/exe")
        os.symlink(self.root + "/jkbase-server.new", self.paths.proc + "/100/exe")
        self.assertIn("WOULD REFUSE: the server program", says())
        self.set(env="JKBASE_SLOW_TIER_CONFIG=/t")
        self.assertIn("WOULD REFUSE: the slow tier", says())
        self.latch("armed 1700000000 api inv100\n")
        self.assertIn("a switch-off is asked for", says())
        self.latch("failed 1700000000 api reload\n")
        self.assertIn("backups are still on", says())
        state = {"arming": "1700000000", "last_ping": 0, "hour": {k: 0 for k in ("wakes", "wake", "slow", "failed", "forced")}}
        for answered, said in (([], "rule D is off"), (["a.example"], "1 answered at the start")):
            self.put(self.paths.watch + "/state.json", json.dumps({**state, "answered": answered}))
            self.assertIn(said, says())

    def test_times(self):
        self.assertEqual(ctl.utc("2026-01-01 00:00"), 1767225600)
        with self.assertRaises(ctl.Refused):
            ctl.utc("yesterday")


if __name__ == "__main__":
    unittest.main()
