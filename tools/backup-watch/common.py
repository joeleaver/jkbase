"""What the watcher, the switch-off and the command share (docs/backup-watch.md): where things are,
the latch, and how the server is asked. Standard library only."""
import os
import re
import subprocess
import sys

SERVER = "jkbase.service"
PATH_UNIT = "jkbase-backup-off.path"
WATCH_UNIT = "jkbase-backup-watch.service"
USER = "jkbase-backup-watch"
KEY = "JKBASE_BACKUP_CONFIG"
FLAG = "--backup-config"
# The slow tier opens its copies with the keys the backup setting brings.
TIER_KEY = "JKBASE_SLOW_TIER_CONFIG"
TIER_FLAG = "--slow-tier-config"

# All that is ever said about why. Rule A's codes don't wait for builds.
URGENT = ("api", "restart", "panic")
CODES = URGENT + ("failed", "forced", "slow", "site")

# The latch: state, arming, code, detail. `armed` is the only state a switch-off begins in; with a code
# it was asked for one, of the server run in its detail, and that stands. `firing` and `restarting` are
# one that goes on. In the IDLE ones nothing can be switched off, or asked for: `arming` is an `arm` at
# work or cut off, with the watcher running already; the others are ends. Only `arm` leads out of those to `armed`.
GOING = ("firing", "restarting")
LIVE = ("armed", *GOING)
ENDS = ("disarmed", "already-off", "refused", "done", "failed")
IDLE = ("arming", *ENDS)
STATE = re.compile(r"(%s) (\d{1,12}) ([a-z]+|-) ([0-9a-z-]{1,64})\n" % "|".join(LIVE + IDLE))


class Paths:
    """Every path in use, under `root` in tests."""

    def __init__(self, root=""):
        self.data = root + "/var/jkbase"
        self.upgrading = self.data + "/.upgrading"
        self.dropins = root + "/etc/systemd/system/jkbase.service.d"
        self.backup_conf = self.dropins + "/95-backups.conf"
        self.watch_dropin = root + f"/etc/systemd/system/{WATCH_UNIT}.d/10-alarm.conf"
        self.etc = root + "/etc/jkbase-backup-watch"
        self.resolv = root + "/etc/resolv.conf"
        # The watcher's own directory: nothing in it is trusted by root.
        self.watch = root + "/var/lib/jkbase-backup-watch"
        self.request = self.watch + "/request"
        # Root's: the watcher can read the latch, and write nothing.
        self.off = root + "/var/lib/jkbase-backup-off"
        self.latch = self.off + "/latch"
        self.latch_lock = self.off + "/latch.lock"
        self.unfinished = self.off + "/unfinished"
        self.arm_lock = self.off + "/arm.lock"
        # Shared with tools/restart-lock.sh. Root's alone: who can open it can hold it.
        self.restart_lock = root + "/run/jkbase-restart.lock"
        self.build_cgroup = root + "/sys/fs/cgroup/jkbase-build"
        self.proc = root + "/proc"


class Latch:
    def __init__(self, name, arming="0", code="-", detail="-"):
        self.name, self.arming, self.code, self.detail = name, arming, code, detail

    def __str__(self):
        return f"{self.name} {self.arming} {self.code} {self.detail}\n"


def read_latch(paths):
    """The latch, or None: a file that isn't whole arms nothing and fires nothing."""
    try:
        with open(paths.latch, encoding="ascii") as f:
            m = STATE.fullmatch(f.read(256))
    except (OSError, UnicodeDecodeError):
        return None
    return Latch(*m.groups()) if m else None


def say(text):
    print(text, file=sys.stderr, flush=True)


def run(argv, timeout, stdin=None):
    """(exit code, stdout). What it says on stderr is dropped: it may hold what mustn't be logged.
    None as the code: it couldn't be run, or took too long."""
    env = {"PATH": os.environ.get("PATH", os.defpath), "LC_ALL": "C"}
    try:
        r = subprocess.run(argv, input=stdin, env=env, timeout=timeout, stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL, text=True, errors="replace",
                           **({} if stdin is not None else {"stdin": subprocess.DEVNULL}))
    except (OSError, subprocess.TimeoutExpired):
        return None, ""
    return r.returncode, r.stdout


def show(unit, *props):
    """`systemctl show` of one unit as a dict, or None if systemd didn't answer it all."""
    rc, out = run(["systemctl", "show", unit, *(f"--property={p}" for p in props)], 30)
    got = dict(line.split("=", 1) for line in out.splitlines() if "=" in line)
    return got if rc == 0 and all(p in got for p in props) else None


# How curl says "no answer". Any other failure is curl's own, and says nothing about the server.
NO_ANSWER = (7, 22, 28, 52, 55, 56)


def healthy():
    """Does the control API answer? None: can't tell."""
    rc, _ = run(["curl", "-q", "-sf", "--noproxy", "*", "-m", "10", "-o", "/dev/null",
                 "http://127.0.0.1:9090/health"], 20)
    return True if rc == 0 else False if rc in NO_ANSWER else None
