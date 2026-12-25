#!/usr/bin/env python3
"""Tests of the command (ctl.py), on a made-up server. As an ordinary user.

  python3 tools/backup-watch/ctl.test.py
"""
import errno
import json
import os
import signal
import unittest

from fakes import CONF, URL, Case
import common
import ctl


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
            if args == ("enable", "--now", ctl.WATCH_UNIT):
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

    def not_armed(self, why):
        with self.assertRaisesRegex(ctl.Refused, why):
            ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^disarmed ")
        self.assertFalse(os.path.exists(self.paths.watch_dropin))
        self.assertIn('"disable", "--now", "jkbase-backup-off.path", "jkbase-backup-watch.service"', self.calls())
        os.unlink(self.root + "/calls")

    def test_arm_leaves_nothing_armed_if_the_watcher_gets_no_journal(self):
        for state in ({"follows": False}, {}, {"follows": "yes"}, {"follows": True, "arming": "1"}):
            self.latch("armed 1700000000 - -\n")  # an earlier arming doesn't come back either
            self.state = state
            self.not_armed("journal doesn't get to the running watcher.*Nothing is armed")
        self.state = {"follows": True}
        ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^armed ")

    def test_arm_cut_off_leaves_nothing_armed(self):
        self.fails = "enable"
        self.not_armed("systemctl failed.*Nothing is armed")
        self.fails = None
        for s in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
            signal.signal(s, signal.default_int_handler)
            self.patch(ctl, "follows", lambda *_, s=s: signal.raise_signal(s))
            self.not_armed("interrupted.*Nothing is armed")
        self.fails = "disable"
        with self.assertRaisesRegex(ctl.Refused, "Not all of it could be undone"):
            ctl.arm(self.paths)
        self.assertRegex(self.latch(), "^disarmed ")

    def at_stop(self, then):
        """`then` happens while an earlier arming's units are being stopped."""
        real = common.run

        def run(argv, *a, **kw):
            if argv[:2] == ["systemctl", "stop"]:
                then()
            return real(argv, *a, **kw)

        self.patch(ctl, "run", run)

    def test_arming_again_cut_off_while_the_units_stop(self):
        for s in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
            signal.signal(s, signal.default_int_handler)
            self.latch("armed 1700000000 - -\n")
            self.at_stop(lambda s=s: signal.raise_signal(s))
            try:
                self.not_armed("interrupted.*Nothing is armed")
            except KeyboardInterrupt:
                self.fail("not undone")

    def test_arming_again_on_a_full_disk(self):
        real, full = ctl.off.write, [self.paths.watch_dropin]

        def write(path, *a):
            if path in full:
                raise OSError(errno.ENOSPC, "No space left on device")
            real(path, *a)

        self.patch(ctl.off, "write", write)
        self.latch("armed 1700000000 - -\n")
        self.not_armed("No space left.*Nothing is armed")
        # Nor can the undoing write: the units are off all the same, and it says what is left.
        full.append(self.paths.latch)
        self.latch("armed 1700000000 - -\n")
        with self.assertRaisesRegex(ctl.Refused, "Not all of it could be undone.*still says armed.*units are off"):
            ctl.arm(self.paths)
        self.assertIn('"disable", "--now", "jkbase-backup-off.path", "jkbase-backup-watch.service"', self.calls())

    def test_a_switch_off_that_begins_during_the_checks_keeps_its_unit(self):
        def fire(*_, **kw):
            self.latch("firing 1700000000 api -\n")
            return 0

        self.latch("armed 1700000000 - -\n")
        self.patch(ctl, "as_watcher", fire)
        with self.assertRaisesRegex(ctl.Refused, "meanwhile"):
            ctl.arm(self.paths)
        self.assertNotIn('"stop"', self.calls())

    def test_a_switch_off_that_begins_while_the_units_stop_gets_its_unit_back(self):
        self.latch("armed 1700000000 - -\n")
        self.at_stop(lambda: self.latch("firing 1700000000 api -\n"))
        with self.assertRaisesRegex(ctl.Refused, "switch-off is at work"):
            ctl.arm(self.paths)
        self.assertEqual(self.latch(), "firing 1700000000 api -\n")
        self.assertIn('"start", "jkbase-backup-off.path"', self.calls().split('"stop"')[1])
        self.assertNotIn('"disable"', self.calls())

    def test_arm_says_if_a_switch_off_is_asked_for_already(self):
        def asked(_, arming):
            self.latch(f"armed {arming} panic inv100\n")
            return True

        self.patch(ctl, "follows", asked)
        ctl.arm(self.paths)
        self.assertIn("asked for already", self.printed[-1])

    def test_arm_leaves_a_switch_off_that_came_meanwhile_alone(self):
        for state in ("firing", "done"):
            def came(_, arming, state=state):
                self.latch(f"{state} {arming} panic -\n")
                return False

            self.latch("disarmed 0 - -\n")
            self.patch(ctl, "follows", came)
            with self.assertRaisesRegex(ctl.Refused, "A switch-off is at work, or was"):
                ctl.arm(self.paths)
            self.assertRegex(self.latch(), f"^{state} ")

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
