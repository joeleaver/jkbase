#!/usr/bin/env python3
"""Tests of the switch-off (off.py), the command (ctl.py) and the lock it shares with a deploy
(tools/restart-lock.sh), on a made-up server. As an ordinary user.

  python3 tools/backup-watch/off.test.py
"""
import fcntl
import os
import signal
import subprocess
import threading
import time
import unittest

from fakes import CONF, HERE, URL, Case
import ctl
import off
import watch
from common import CODES


class SwitchOff(Case):
    def setUp(self):
        super().setUp()
        self.patch(off, "STEP", 0.02)
        self.patch(off, "BUILD_WAIT", 0.3)
        self.patch(off, "API_WAIT", 1)

    def ask(self, code="failed"):
        self.put(self.paths.request, code + "\n")

    def go(self, code="failed"):
        self.ask(code)
        return off.switch_off(self.paths)

    def untouched(self, latch="armed 1700000000 - -\n"):
        self.assertEqual(self.sys()["restarts"], 0)
        with open(self.paths.backup_conf, encoding="utf-8") as f:
            self.assertEqual(f.read(), CONF)
        if latch:
            self.assertEqual(self.latch(), latch)
        self.assertFalse(os.path.lexists(self.paths.request))
        self.assertFalse(os.path.lexists(self.paths.unfinished))

    def is_off(self, code="failed"):
        self.assertEqual(self.latch(), f"done 1700000000 {code} -\n")
        self.assertEqual(self.sys()["restarts"], 1)
        self.assertIs(off.process(self.paths)[1], False)
        for gone in (self.paths.backup_conf, self.paths.request, self.paths.unfinished, self.paths.upgrading):
            self.assertFalse(os.path.lexists(gone), gone)
        with open(self.paths.off + "/95-backups.conf.1700000000", encoding="utf-8") as f:
            self.assertEqual(f.read(), CONF)

    def test_it_switches_off_with_the_deploys_flag(self):
        self.assertEqual(self.go(), 0)
        self.is_off()
        stamp = int(self.sys()["flag"].split("\n")[0])
        self.assertLess(abs(time.time() - stamp), 30)

    def test_once_per_arming(self):
        self.go()
        # Backups are on again by a person's hand; the latch isn't.
        self.put(self.paths.backup_conf, CONF)
        self.set(conf=True, sticky=True)
        subprocess.run(["systemctl", "restart", "jkbase.service"], check=False)
        restarts = self.sys()["restarts"]
        for code in CODES:
            self.assertEqual(self.go(code), 0)
            self.assertFalse(os.path.lexists(self.paths.request))
        self.assertEqual(self.sys()["restarts"], restarts)
        self.assertTrue(os.path.exists(self.paths.backup_conf))

    def test_not_armed_or_no_whole_latch(self):
        for text in ("disarmed 1700000000 - -\n", "", "armed", "armed 1700000000 - -\narmed 1 - -\n", "Armed 1 - -\n"):
            self.latch(text)
            self.go()
            self.untouched(text)
        os.unlink(self.paths.latch)
        self.go()
        self.untouched(None)

    def test_only_the_fixed_codes(self):
        for text in ("", "failed", "failed\n\n", "failed; reboot\n", "$(reboot)\n", "done\n", "x" * 100000, "\0\n"):
            self.put(self.paths.request, text)
            off.switch_off(self.paths)
            self.untouched()
            if text.strip():
                self.assertNotIn("reboot", self.calls() + "".join(self.said))

    def test_a_request_that_is_no_file(self):
        self.put(self.root + "/elsewhere", "failed\n")
        makers = [lambda p: os.symlink(self.root + "/elsewhere", p), os.mkfifo, os.mkdir]
        for make in makers:
            make(self.paths.request)
            off.switch_off(self.paths)
            self.untouched()
        self.assertTrue(os.path.exists(self.root + "/elsewhere"))

    def test_backups_already_off(self):
        self.put(self.paths.proc + "/100/environ", "A=1\0")
        self.assertEqual(self.go(), 0)
        self.untouched("already-off 1700000000 failed -\n")

    def test_a_dropin_that_holds_more(self):
        for more in (CONF + "LimitNOFILE=1\n", CONF + "Environment=B=1\n", CONF.replace("=/etc", "=/etc B=1 "),
                     CONF.replace(".toml", ".toml\\"), CONF + "# x \\\nLimitNOFILE=1\n", CONF + "[Unit]\n", "[Service]\n",
                     CONF.replace("operator", "operator \\")):
            self.latch("armed 1700000000 - -\n")
            self.put(self.paths.backup_conf, more)
            self.assertEqual(self.go(), 1, more)
            self.assertEqual(self.latch(), "refused 1700000000 failed dropin\n")
            self.assertEqual(self.sys()["restarts"], 0)
            with open(self.paths.backup_conf, encoding="utf-8") as f:
                self.assertEqual(f.read(), more)

    def test_a_dropin_that_is_a_link(self):
        os.rename(self.paths.backup_conf, self.root + "/conf")
        os.symlink(self.root + "/conf", self.paths.backup_conf)
        self.go()
        self.assertEqual(self.latch(), "refused 1700000000 failed dropin\n")

    def test_the_setting_is_made_elsewhere_too(self):
        def env_file():
            self.put(self.root + "/env", "A=1\nJKBASE_BACKUP_CONFIG=/y\n")

        def argument():
            self.set(args=" --backup-config /y")

        def dropin():  # which only shows once ours is gone
            self.set(env='"JKBASE_BACKUP_CONFIG=/y z"')

        for elsewhere in (env_file, argument, dropin):
            self.latch("armed 1700000000 - -\n")
            elsewhere()
            self.assertEqual(self.go(), 1)
            # What shows beforehand is refused before anything was moved.
            self.assertEqual("daemon-reload" in self.calls(), elsewhere is dropin)
            self.untouched("refused 1700000000 failed elsewhere\n")
            self.put(self.root + "/env", "A=1\n")
            self.set(args="", env="")

    def test_a_build_nobody_judged_is_not_started(self):
        os.unlink(self.paths.proc + "/100/exe")
        self.put(self.paths.proc + "/100/exe", "the old program")
        self.assertEqual(self.go(), 1)
        self.untouched("refused 1700000000 failed program\n")

    def test_it_says_so_if_it_did_not_work(self):
        self.set(sticky=True)
        self.assertEqual(self.go(), 1)
        self.assertEqual(self.latch(), "failed 1700000000 failed still-on\n")
        self.latch("armed 1700000000 - -\n")
        self.put(self.paths.backup_conf, CONF)
        self.set(sticky=False, health=7, conf=True)
        self.go()
        self.assertEqual(self.latch(), "failed 1700000000 failed api\n")
        self.assertFalse(os.path.exists(self.paths.upgrading))

    # --- builds ---

    def build(self, how):
        if how == "vm":
            self.put(self.paths.build_cgroup + "/cgroup.events", "populated 1\nfrozen 0\n")
        elif how == "work":
            os.makedirs(self.paths.data + "/builds/p/7")
        elif how == "staging":
            os.makedirs(self.paths.data + "/hosting/p/.staging-build-7")
        else:
            os.unlink(self.paths.build_cgroup + "/cgroup.events")  # can't tell

    def test_it_waits_for_builds_but_not_for_ever(self):
        self.assertFalse(off.building(self.paths))
        for how in ("vm", "work", "staging", "unknown"):
            with self.subTest(how):
                self.build(how)
                self.assertTrue(off.building(self.paths))
                self.tearDown()
                self.doCleanups()
                self.setUp()
        self.build("vm")
        looks, was = [], off.building
        self.patch(off, "building", lambda p: (looks.append(self.sys()["restarts"]), was(p))[1])
        self.go("slow")
        self.assertGreater(looks.count(0), 3)
        self.is_off("slow")

    def test_rule_a_does_not_wait_for_builds(self):
        self.patch(off, "building", lambda _: self.fail("looked for builds"))
        for code in ("api", "restart", "panic"):
            self.go(code)
            self.is_off(code)
            self.tearDown()
            self.doCleanups()
            self.setUp()

    def test_it_goes_on_when_the_build_ends(self):
        self.patch(off, "BUILD_WAIT", 60)
        self.build("vm")
        threading.Timer(0.2, self.put, (self.paths.build_cgroup + "/cgroup.events", "populated 0\n")).start()
        self.go()
        self.is_off()

    # --- deploys ---

    def test_a_fresh_flag_means_wait_and_judge_anew(self):
        self.flag()
        threading.Timer(0.2, os.unlink, (self.paths.upgrading,)).start()
        start = time.monotonic()
        self.go("api")
        self.assertGreater(time.monotonic() - start, 0.15)
        self.untouched()

    def test_a_stale_flag_is_nothing(self):
        for age in (400, -400):
            self.assertFalse(self.flag(age) or off.deploy_flag(self.paths))
        self.flag(400)
        self.go()
        self.is_off()

    def hold(self):
        fd = os.open(self.paths.restart_lock, os.O_RDWR | os.O_CREAT, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX)
        return fd

    def test_a_deploy_that_has_the_lock_is_waited_for(self):
        fd = self.hold()
        threading.Timer(0.2, os.close, (fd,)).start()
        self.go("api")
        self.untouched()

    def test_a_deploy_that_never_ends(self):
        fd = self.hold()
        self.patch(off, "DEPLOY_WAIT", 0.1)
        self.go("api")
        self.untouched()
        os.close(fd)

    def test_disarmed_while_it_waits(self):
        fd = self.hold()

        def disarm():
            self.assertTrue(off.move_latch(self.paths, ("armed",), off.Latch("disarmed", "1700000000")))
            os.close(fd)

        threading.Timer(0.2, disarm).start()
        self.go("api")
        self.untouched("disarmed 1700000000 - -\n")

    def test_the_lock_is_held_from_the_last_look_to_the_end(self):
        def free():
            fd = os.open(self.paths.restart_lock, os.O_RDWR)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                return True
            except BlockingIOError:
                return False
            finally:
                os.close(fd)

        seen = []
        for name in ("obstacle", "put_aside", "restart", "healthy", "drop_own_flag"):
            was = getattr(off, name)
            self.patch(off, name, lambda *a, was=was, name=name: (seen.append((name, free())), was(*a))[1])
        self.go()
        self.is_off()
        self.assertEqual(seen, [(n, False) for n in ("obstacle", "put_aside", "restart", "healthy", "drop_own_flag")])
        self.assertTrue(free())
        self.assertEqual(os.stat(self.paths.restart_lock).st_mode & 0o777, 0o600)

    # --- cut off halfway ---

    def killed_at(self, n):
        """The switch-off in a process of its own that dies before its n-th step. True if it did."""
        pid = os.fork()
        if pid:
            return os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == 9
        left = [n]

        def dying(f):
            def g(*a, **kw):
                left[0] -= 1
                if left[0] < 0:
                    os._exit(9)
                return f(*a, **kw)
            return g

        try:
            for thing, name in ((off, "run"), (os, "replace"), (os, "unlink"), (os, "fsync"), (off, "healthy")):
                setattr(thing, name, dying(getattr(thing, name)))
            off.switch_off(self.paths)
        finally:
            os._exit(0)

    def test_killed_at_every_step(self):
        n, in_between = 0, set()
        while True:
            with self.subTest(step=n):
                self.ask()
                died = self.killed_at(n)
                if died:
                    now = self.latch().split()[0]
                    in_between.add(now)
                    # What the path unit starts it for is there until all is done.
                    self.assertTrue(os.path.exists(self.paths.request) or now == "done")
                    if now in ("firing", "restarting"):
                        self.assertTrue(os.path.exists(self.paths.unfinished))
                        os.unlink(self.paths.request)  # nor does the rest hang on the watcher
                    self.killed_at(n)  # and once more
                    off.switch_off(self.paths)
                self.is_off()
            self.tearDown()
            self.doCleanups()
            self.setUp()
            if not died:
                break
            n += 1
        self.assertGreater(n, 15)
        self.assertEqual(in_between, {"armed", "firing", "restarting", "done"})

    def test_a_reboot_halfway(self):
        # The drop-in was gone, so the server came up without backups: nothing to restart.
        self.latch("firing 1700000000 api -\n")
        off.put_aside(self.paths, off.read_latch(self.paths))
        self.put(self.paths.proc + "/100/environ", "A=1\0")
        off.switch_off(self.paths)
        self.assertEqual(self.latch(), "done 1700000000 api -\n")
        self.assertEqual(self.sys()["restarts"], 0)

    def test_a_restart_asked_for_is_not_asked_again(self):
        self.latch("restarting 1700000000 api inv100\n")
        self.set(props={"ActiveState": "deactivating"})
        off.switch_off(self.paths)
        self.assertEqual(self.sys()["restarts"], 0)


class Lock(Case):
    """tools/restart-lock.sh against the switch-off's own lock."""

    def deploy(self, then):
        self.put(self.root + "/bin/sudo", '#!/bin/sh\nexec "$@"\n', 0o755)
        env = {**os.environ, "JKBASE_RESTART_LOCK": self.paths.restart_lock, "JKBASE_RESTART_LOCK_WAIT": "0"}
        script = f"set -euo pipefail; source {HERE}/../restart-lock.sh; jkbase_restart_lock; echo has it; {then}"
        return subprocess.Popen(["bash", "-c", script], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                stdin=subprocess.PIPE, text=True, start_new_session=True)

    def lock_is_free(self, within=0.0):
        self.patch(off, "DEPLOY_WAIT", within)
        self.patch(off, "STEP", 0.02)
        fd, _ = off.take_restart_lock(self.paths)
        if fd is not None:
            os.close(fd)
        return fd is not None

    def test_a_deploy_keeps_the_switch_off_out(self):
        p = self.deploy("read -r x; jkbase_restart_unlock; echo gave it up; read -r x")
        self.assertEqual(p.stdout.readline(), "has it\n")
        self.assertEqual(os.stat(self.paths.restart_lock).st_mode & 0o777, 0o600)
        self.assertFalse(self.lock_is_free())
        p.stdin.write("\n")
        p.stdin.flush()
        self.assertEqual(p.stdout.readline(), "gave it up\n")
        self.assertTrue(self.lock_is_free(5))
        p.communicate("\n")
        self.assertEqual(p.returncode, 0)

    def test_a_deploy_that_dies_lets_go(self):
        # Even with a child of its own left behind.
        p = self.deploy("sleep 30 & sleep 30")
        self.assertEqual(p.stdout.readline(), "has it\n")
        self.assertFalse(self.lock_is_free())
        os.kill(p.pid, signal.SIGKILL)
        self.assertTrue(self.lock_is_free(5))
        os.killpg(p.pid, signal.SIGKILL)
        p.communicate()

    def test_a_deploy_stops_while_the_switch_off_is_at_work(self):
        fd, waited = off.take_restart_lock(self.paths)
        self.assertFalse(waited)
        out, err = self.deploy("true").communicate()
        os.close(fd)
        self.assertEqual(out, "")
        self.assertIn("switch-off is at work", err)

    def test_the_deploy_script_holds_it_from_the_build_to_the_api(self):
        with open(HERE + "/../deploy-server.sh", encoding="utf-8") as f:
            lines = [line.strip() for line in f]
        order = [lines.index(x) for x in (
            "git pull --ff-only", "jkbase_restart_lock", 'echo "Building jkbase-server + CLI..."',
            "{ date +%s; echo \"$$\"; } | sudo tee /var/jkbase/.upgrading >/dev/null", "sudo systemctl restart jkbase",
            'echo "API ready after $(( $(date +%s) - start ))s."', "jkbase_restart_unlock")]
        self.assertEqual(order, sorted(order))

    def test_a_deploy_waits_longer_than_a_switch_off_takes(self):
        with open(HERE + "/../restart-lock.sh", encoding="utf-8") as f:
            self.assertIn("JKBASE_RESTART_LOCK_WAIT:-1500}", f.read())
        self.assertGreater(1500, off.BUILD_WAIT + 400 + off.API_WAIT)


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
        self.put(self.paths.etc + "/sites", "a.example\n-K /etc/passwd\n")
        self.refused("host names")
        self.put(self.paths.etc + "/sites", "")
        self.put(self.paths.proc + "/100/environ", "A=1\0")
        self.refused("aren't on")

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

    def test_times(self):
        self.assertEqual(ctl.utc("2026-01-01 00:00"), 1767225600)
        with self.assertRaises(ctl.Refused):
            ctl.utc("yesterday")


assert watch  # its `say` is caught too: fakes.py looks for the module
if __name__ == "__main__":
    unittest.main()
