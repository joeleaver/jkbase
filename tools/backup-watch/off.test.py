#!/usr/bin/env python3
"""Tests of the switch-off (off.py) and the lock it shares with a deploy (tools/restart-lock.sh), on a made-up server. As an ordinary user.

  python3 tools/backup-watch/off.test.py
"""
import fcntl
import os
import signal
import subprocess
import threading
import time
import unittest

from fakes import CONF, HERE, Case
import off
from common import CODES


class SwitchOff(Case):
    def setUp(self):
        super().setUp()
        self.patch(off, "STEP", 0.02)
        self.patch(off, "BUILD_WAIT", 0.3)
        self.patch(off, "API_WAIT", 1)
        self.patch(off, "RELOAD_PAUSE", 0)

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
        for text in ("disarmed 1700000000 - -\n", "arming 1700000000 - -\n", "", "armed", "armed 1700000000 - -\narmed 1 - -\n", "Armed 1 - -\n"):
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

        def unit():
            self.put(self.root + "/jkbase.service", "[Service]\nEnvironment=JKBASE_BACKUP_CONFIG=/y\n")

        def dropin():
            self.put(self.root + "/service.d/all.conf", '[Service]\nEnvironment="B=1" "JKBASE_BACKUP_CONFIG=/y z"\n')

        def dropin_not_loaded():
            self.put(self.paths.dropins + "/50-x.conf", "[Service]\nEnvironment=JKBASE_BACKUP_CONFIG=/y\n")

        def manager():  # which only shows once ours is gone
            self.set(env='"JKBASE_BACKUP_CONFIG=/y z"')

        for elsewhere in (env_file, argument, unit, dropin, dropin_not_loaded, manager):
            self.latch("armed 1700000000 - -\n")
            elsewhere()
            self.assertEqual(self.go(), 1)
            # What shows beforehand is refused before anything was moved.
            self.assertEqual("daemon-reload" in self.calls(), elsewhere is manager, elsewhere)
            self.untouched("refused 1700000000 failed elsewhere\n")
            self.put(self.root + "/env", "A=1\n")
            for f in ("jkbase.service", "service.d/all.conf"):
                self.put(f"{self.root}/{f}", "[Service]\n")
            if elsewhere is dropin_not_loaded:
                os.unlink(self.paths.dropins + "/50-x.conf")
            self.set(args="", env="")

    def tier(self, how):
        if how == "process":
            self.put(self.paths.proc + "/100/environ", "JKBASE_BACKUP_CONFIG=/x\0JKBASE_SLOW_TIER_CONFIG=/t\0")
        elif how == "argument":
            self.put(self.paths.proc + "/100/cmdline", "jkbase-server\0--slow-tier-config=/t\0")
        elif how == "unit's argument":
            self.set(args=" --slow-tier-config /t")
        elif how == "environment":
            self.set(env="JKBASE_SLOW_TIER_CONFIG=/t")
        elif how == "file":
            self.put(self.root + "/env", "JKBASE_SLOW_TIER_CONFIG=/t\n")
        elif how == "drop-in":
            self.put(self.paths.dropins + "/50-x.conf", "[Service]\nEnvironment=JKBASE_SLOW_TIER_CONFIG=/t\n")

    TIERS = ("process", "argument", "unit's argument", "environment", "file", "drop-in")

    def test_the_slow_tier_keeps_its_keys(self):
        for how in self.TIERS:
            with self.subTest(how):
                self.tier(how)
                self.assertEqual(self.go("api"), 1)
                self.assertNotIn("daemon-reload", self.calls())
                self.untouched("refused 1700000000 api tier\n")
                self.again()

    def test_the_slow_tier_configured_while_it_waits_for_builds(self):
        self.patch(off, "building", lambda _: self.tier("file"))
        self.assertEqual(self.go(), 1)
        self.assertEqual(self.calls().count('"daemon-reload"'), 2)
        self.untouched("refused 1700000000 failed tier\n")
        self.assertTrue(self.sys()["conf"], "systemd knows that the drop-in is back")

    def again(self):
        self.tearDown()
        self.doCleanups()
        self.setUp()

    def test_a_reload_that_fails(self):
        self.set(reload_fails=2)
        self.assertEqual(self.go(), 0)
        self.is_off()
        self.again()
        self.set(reload_fails=9)
        before = self.calls().count('"daemon-reload"')
        self.assertEqual(self.go(), 1)
        # Again once the drop-in is back: one that timed out may have been done without it.
        self.assertEqual(self.calls().count('"daemon-reload"') - before, 2 * off.RELOADS)
        self.untouched("failed 1700000000 failed reload\n")
        self.assertFalse(os.path.exists(self.paths.off + "/95-backups.conf.1700000000"))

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

    def restarted(self, count="0", state="active"):
        self.set(props={"InvocationID": "inv101", "NRestarts": count, "ActiveState": state})

    def meanwhile(self, by_flag, then=lambda: None):
        """A deploy is at work when the request comes; `then` is what it did by the time it lets go."""
        fd = None if by_flag else self.hold()
        if by_flag:
            self.flag()

        def over():
            then()
            if by_flag:
                os.unlink(self.paths.upgrading)
            else:
                os.close(fd)

        t = threading.Timer(0.2, over)
        t.start()
        self.addCleanup(t.join)
        start = time.monotonic()
        rc = self.go("api")
        self.assertGreater(time.monotonic() - start, 0.15)
        return rc

    def test_after_a_deploy_that_restarted_the_server_it_is_judged_anew(self):
        for by_flag in (False, True):
            self.assertEqual(self.meanwhile(by_flag, self.restarted), 0)
            self.untouched()
            # What it asks of the new server is a new request, and goes.
            self.set(props={"InvocationID": "inv100"})
            self.go("slow")
            self.is_off("slow")
            self.again()

    def test_after_a_deploy_that_restarted_nothing_the_request_stands(self):
        # It died, or its build failed, or only its flag was left.
        for by_flag in (False, True):
            self.assertEqual(self.meanwhile(by_flag), 0)
            self.is_off("api")
            self.again()

    def test_a_deploy_that_failed_and_left_its_build(self):
        def built():
            os.unlink(self.paths.proc + "/100/exe")
            self.put(self.paths.proc + "/100/exe", "the old program")

        self.assertEqual(self.meanwhile(False, built), 1)
        self.untouched("refused 1700000000 api program\n")

    def test_a_crash_meanwhile_is_no_restart_by_somebody(self):
        self.assertEqual(self.meanwhile(False, lambda: self.restarted("1")), 0)
        self.is_off("api")

    def test_a_server_somebody_stopped_is_not_started(self):
        self.assertEqual(self.meanwhile(False, lambda: self.set(props={"ActiveState": "inactive"})), 0)
        self.untouched()

    def test_the_server_it_was_asked_of_outlasts_this_process(self):
        # Asked of inv99; cut off while it waited, and inv100 is a deploy's.
        self.latch("armed 1700000000 api inv99\n")
        self.ask("slow")
        self.assertEqual(off.switch_off(self.paths), 0)
        self.untouched()
        # The same server still: the first request stands, whatever the second one says.
        for second in ("slow\n", "junk\n"):
            self.latch("armed 1700000000 api inv100\n")
            self.put(self.paths.request, second)
            self.assertEqual(off.switch_off(self.paths), 0)
            self.is_off("api")
            self.again()

    def test_armed_anew_while_it_waits(self):
        self.meanwhile(False, lambda: self.latch("armed 1700009999 - -\n"))
        self.assertEqual((self.latch(), self.sys()["restarts"]), ("armed 1700009999 - -\n", 0))
        self.assertTrue(os.path.exists(self.paths.request), "it may be the new watcher's")

    def test_an_answer_of_systemds_that_is_no_id(self):
        self.set(props={"InvocationID": ""})
        self.assertEqual(off.invocation(), "none")
        self.set(dead=True)
        self.assertEqual(off.invocation(), "none")
        self.assertFalse(off.replaced("inv100"))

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
        seen, was = [], off.obstacle
        self.patch(off, "obstacle", lambda *a, **kw: (seen.append(closed), was(*a, **kw))[1])
        closed = []
        threading.Timer(0.2, lambda: (closed.append(1), os.close(fd))).start()
        self.go("api")
        self.assertEqual(seen[0], [1])

    def test_a_deploy_that_never_ends(self):
        self.patch(off, "DEPLOY_WAIT", 0.1)
        for by_flag in (False, True):
            fd = None if by_flag else self.hold()
            if by_flag:
                self.flag()
            self.assertEqual(self.go("api"), 0)
            # Nothing done, nothing forgotten: the path unit starts the next wait.
            self.assertEqual(self.latch(), "armed 1700000000 api inv100\n")
            self.assertEqual(self.sys()["restarts"], 0)
            self.assertTrue(os.path.exists(self.paths.request))
            if fd is not None:
                os.close(fd)
            else:
                os.unlink(self.paths.upgrading)
            off.switch_off(self.paths)
            self.is_off("api")
            self.again()
            self.patch(off, "DEPLOY_WAIT", 0.1)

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
            self.patch(off, name, lambda *a, was=was, name=name, **kw: (seen.append((name, free())), was(*a, **kw))[1])
        self.go()
        self.is_off()
        self.assertEqual(seen, [(n, False) for n in ("obstacle", "put_aside", "obstacle", "restart", "healthy", "drop_own_flag")])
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
        # Nor if it only waits its turn at systemd's.
        self.again()
        self.latch("restarting 1700000000 api inv100\n")
        self.set(job="1234")
        off.switch_off(self.paths)
        self.assertEqual(self.sys()["restarts"], 0)
        self.set(job="")
        self.latch("restarting 1700000000 api inv100\n")
        off.switch_off(self.paths)
        self.assertEqual(self.sys()["restarts"], 1)

    def test_the_latch_is_changed_by_one_at_a_time(self):
        fd = os.open(self.paths.latch_lock, os.O_RDWR | os.O_CREAT, 0o600)
        fcntl.flock(fd, fcntl.LOCK_EX)
        t = threading.Thread(target=off.move_latch, args=(self.paths, ("armed",), off.Latch("disarmed", "1")))
        t.start()
        t.join(0.3)
        self.assertEqual((t.is_alive(), self.latch()), (True, "armed 1700000000 - -\n"))
        os.close(fd)
        t.join(10)
        self.assertEqual(self.latch(), "disarmed 1 - -\n")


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
        fd = off.take_restart_lock(self.paths)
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
        fd = off.take_restart_lock(self.paths)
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
            'echo "API ready after $(( $(date +%s) - start ))s."',
            # A trap left behind would take the flag from under a switch-off that comes next.
            "sudo rm -f /var/jkbase/.upgrading", "trap - EXIT", "jkbase_restart_unlock")]
        self.assertEqual(order, sorted(order))

    def test_a_deploy_waits_longer_than_a_switch_off_takes(self):
        with open(HERE + "/../restart-lock.sh", encoding="utf-8") as f:
            self.assertIn("JKBASE_RESTART_LOCK_WAIT:-2100}", f.read())
        reloads = off.RELOADS * (off.RELOAD_WAIT + off.RELOAD_PAUSE)
        most = off.FRESH + off.BUILD_WAIT + reloads + off.RESTART_WAIT + off.API_WAIT
        self.assertGreater(2100, most)
        with open(HERE + "/../units/jkbase-backup-off.service", encoding="utf-8") as f:
            self.assertIn("\nTimeoutStartSec=3h\n", f.read())
        self.assertGreater(3 * 3600, off.DEPLOY_WAIT + most)


if __name__ == "__main__":
    unittest.main()
