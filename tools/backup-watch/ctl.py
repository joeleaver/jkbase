#!/usr/bin/python3 -I
"""jkbase-backup-watch: a person's side of the backup watcher (docs/backup-watch.md). As root.

  jkbase-backup-watch baseline "<from>" "<until>"   record the usual hours, from before backups were on
                                                    (UTC, YYYY-MM-DD HH:MM; 1 to 48 hours)
  jkbase-backup-watch arm                           watch from now on; one switch-off may follow.
                                                    Not while armed: disarm first
  jkbase-backup-watch disarm                        stop watching; nothing will be switched off
  jkbase-backup-watch status                        how it stands
"""
import calendar
import contextlib
import fcntl
import ipaddress
import json
import os
import re
import signal
import socket
import stat
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
import off  # noqa: E402
import watch  # noqa: E402
from common import (ENDS, GOING, IDLE, LIVE, PATH_UNIT, SERVER, USER, WATCH_UNIT, Latch, Paths,  # noqa: E402
                    read_latch, run, say, show)

UNREADY = {3: "there is no baseline: run `jkbase-backup-watch baseline` first",
           4: "the API doesn't answer",
           5: "the watcher can't read the server's journal",
           6: "the server's journal has no sign of life of the last minutes: a server from before it "
              "gave one, or RUST_LOG hides it"}


SIGNALS = (signal.SIGHUP, signal.SIGTERM, signal.SIGINT)
FOLLOW_WAIT = 180  # for the running watcher to say it gets the journal: it looks once a minute


class Refused(Exception):
    pass


def as_watcher(*args, **kw):
    """watch.py as the watcher's user: what parses the journal never runs as root."""
    script = os.path.join(os.path.dirname(os.path.realpath(__file__)), "watch.py")
    return subprocess.run([sys.executable, "-I", script, *args], user=USER, group=USER,
                          extra_groups=["systemd-journal"], cwd="/", stdin=subprocess.DEVNULL,
                          check=False, **kw).returncode


def utc(text):
    for form in ("%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"):
        with contextlib.suppress(ValueError):
            return calendar.timegm(time.strptime(text, form))
    raise Refused("a time is written YYYY-MM-DD HH:MM, in UTC")


def alarm_host(paths):
    """The host in the alarm's address. The address itself is a secret: it is in no message."""
    path = paths.etc + "/alarm-url"
    try:
        st = os.lstat(path)
        with open(path, encoding="ascii") as f:
            url = f.read(1000).strip()
    except (OSError, UnicodeDecodeError):
        raise Refused(f"{path} can't be read: put the alarm's address there") from None
    if not stat.S_ISREG(st.st_mode) or st.st_uid != os.geteuid() or st.st_mode & 0o077:
        raise Refused(f"{path} must be a file of root's that nobody else can read (mode 0600)")
    if not watch.ADDRESS.fullmatch(url):
        raise Refused(f"what is in {path} is no https address")
    return re.match(r"https://([^/:]+)", url)[1]


def way_out(paths, host):
    """The addresses the watcher may talk to besides loopback: the alarm's, and the resolver's."""
    try:
        found = {a[4][0] for a in socket.getaddrinfo(host, 443, proto=socket.IPPROTO_TCP)}
    except OSError:
        raise Refused("the alarm's host has no address now") from None
    with contextlib.suppress(OSError), open(paths.resolv, encoding="ascii", errors="replace") as f:
        for line in f:
            m = re.match(r"nameserver\s+([0-9A-Fa-f.:]+)\s*$", line)
            if m:
                found.add(m[1])
    return sorted(a for a in found if not ipaddress.ip_address(a).is_loopback)


def systemctl(*args):
    if run(["systemctl", *args], 300)[0] != 0:
        raise Refused(f"`systemctl {' '.join(args)}` failed")


def own_word(paths, name):
    """A file of the watcher's, which it can make anything at all: for numbers and booleans, never text."""
    fd = os.open(f"{paths.watch}/{name}.json", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with open(fd, encoding="ascii") as f:
        return json.loads(f.read(64 << 20))


UNREADABLE = (OSError, ValueError, KeyError, TypeError, AttributeError, RecursionError, OverflowError)


@contextlib.contextmanager
def alone(paths, wait=False):
    """One `arm` at a time, and no units stopped by a `disarm` that another `arm` has just started. Let
    go by the kernel, however this ends."""
    fd = os.open(paths.arm_lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if not wait:
                raise Refused("another `arm` or `disarm` is at work") from None
            print("waiting for the `arm` or `disarm` at work to end")
            fcntl.flock(fd, fcntl.LOCK_EX)
        yield
    finally:
        os.close(fd)


def go_on(paths, mine, cut):
    """Asked between any two steps of `arm`. A signal only leaves its mark in `cut`: raised from the
    handler, a second one would break off the undoing of the first."""
    if cut:
        raise Refused("interrupted")
    if str(read_latch(paths)) != str(mine):
        raise Refused("disarmed meanwhile")


def await_journal(paths, mine, cut):
    """Until the journal gets to the watcher that runs now. Asked of itself: `ready` runs outside its sandbox."""
    end = time.monotonic() + FOLLOW_WAIT
    while time.monotonic() < end:
        go_on(paths, mine, cut)
        with contextlib.suppress(*UNREADABLE):
            state = own_word(paths, "state")
            if state["arming"] == mine.arming and state["follows"] is True:
                return
        time.sleep(1)
    raise Refused(f"the server's journal doesn't get to the running watcher: see `journalctl -u {WATCH_UNIT}`")


def arm(paths):
    with alone(paths):
        start(paths)


def start(paths):
    """Nothing is armed when it begins, nor until its last step: up to there it can end anywhere, killed
    too, and only units that do nothing are left. So the undoing never meets a switch-off."""
    now = read_latch(paths)
    if now and now.name in GOING:
        raise Refused("a switch-off is at work")
    if now and now.name == "armed":
        raise Refused("it is armed already: `jkbase-backup-watch disarm` first")
    host = alarm_host(paths)
    try:
        sites = watch.read_hosts(paths.etc + "/sites")
    except (OSError, ValueError):
        raise Refused(f"{paths.etc}/sites must be a list of host names, one a line") from None
    # Everything that would make the switch-off refuse, said now and not in the hour of need.
    _, on = off.process(paths)
    if on is None:
        raise Refused("the server doesn't run")
    if not on:
        raise Refused("backups aren't on in the running server: nothing to switch off")
    why = off.obstacle(paths)
    if why:
        raise Refused(off.OBSTACLES[why])
    rc = as_watcher("ready")
    if rc:
        raise Refused(UNREADY.get(rc, "the watcher can't start"))
    allowed = way_out(paths, host)

    mine, cut = Latch("arming", str(int(time.time()))), []
    for s in SIGNALS:
        if signal.getsignal(s) != signal.SIG_IGN:  # told to outlive a lost connection (nohup)
            signal.signal(s, lambda *_: cut.append(1))
    try:
        off.move_latch(paths, (None, *IDLE), mine)
        go_on(paths, mine, cut)
        # An ended arming's may still run: they would keep its number and its settings.
        systemctl("stop", WATCH_UNIT, PATH_UNIT)
        off.clear(paths)  # nor is what it asked for asked of this one
        os.makedirs(os.path.dirname(paths.watch_dropin), mode=0o755, exist_ok=True)
        off.write(paths.watch_dropin, "# From `jkbase-backup-watch arm`: the alarm's addresses, and the resolver's.\n"
                  "[Service]\n" + "".join(f"IPAddressAllow={a}\n" for a in allowed))
        systemctl("daemon-reload")
        go_on(paths, mine, cut)
        systemctl("enable", "--now", PATH_UNIT, WATCH_UNIT)
        print("started: waiting up to 3 minutes for the watcher to get the server's journal")
        await_journal(paths, mine, cut)
        go_on(paths, mine, cut)
        if not off.move_latch(paths, mine, Latch("armed", mine.arming)):
            raise Refused("disarmed meanwhile")
    except Exception as e:  # noqa: BLE001 - whatever it is, it isn't left half done
        raise Refused(f"{e}. {undo(paths, mine)}") from None
    with contextlib.suppress(OSError):  # armed, also if the terminal is gone by now
        print("armed: watching the server" + (f" and {len(sites)} sites" if sites else "; no sites are listed, so rule D is off"))


def undo(paths, mine):
    """Takes back what `arm` began; says how it stands then."""
    for s in SIGNALS:  # for the systemctl it starts: a lost terminal ends those as well
        signal.signal(s, signal.SIG_IGN)
    with contextlib.suppress(OSError):  # on a full disk it stays `arming`, which arms nothing either
        off.move_latch(paths, mine, Latch("disarmed", mine.arming))
    now = read_latch(paths)
    if now and now.name in LIVE:  # its last step was done, and failed only to say so
        return f"Yet the latch says {now.name}, and the units run: see `status`"
    try:
        units_off(paths)
    except Refused as e:
        return str(e)
    return "Nothing is armed"


def units_off(paths):
    """Once nothing is armed: until then they are what a switch-off needs."""
    try:
        systemctl("disable", "--now", PATH_UNIT, WATCH_UNIT)
        off.clear(paths)
        with contextlib.suppress(FileNotFoundError):
            os.unlink(paths.watch_dropin)
        systemctl("daemon-reload")
    except (Refused, OSError) as e:
        raise Refused(f"Nothing is armed, but not all was cleared away: {e}") from None


def unlatch(paths):
    now, states = read_latch(paths), (None, "armed", *IDLE)
    try:
        moved = off.move_latch(paths, states, Latch("disarmed", now.arming if now else "0"))
    except OSError:  # a full disk, say: no latch arms nothing either
        moved = off.move_latch(paths, states, None)
    if not moved:
        raise Refused("a switch-off is at work: see `status`")


def disarm(paths):
    unlatch(paths)  # an `arm` at work sees it, and gives up
    with alone(paths, wait=True):
        unlatch(paths)  # one that was still at its checks didn't
        units_off(paths)
    print("disarmed")


def ago(t):
    return f"{int(time.time() - t) // 60} min ago"


def status(paths):
    latch = read_latch(paths)
    if latch is None:
        print("latch      none that can be read: nothing is armed")
    else:
        since = f", {'begun' if latch.name == 'arming' else 'armed'} {time.strftime('%Y-%m-%d %H:%M UTC', time.gmtime(int(latch.arming)))}" if latch.arming != "0" else ""
        why = {**off.OBSTACLES, **off.FAULTS}.get(latch.detail, latch.detail)
        print(f"latch      {latch.name}{since}" + (f", reason: {latch.code}" if latch.code != "-" else "")
              + (f", {why}" if latch.name in ENDS and latch.detail != "-" else ""))
        if latch.name == "arming":
            print("not armed  `arm` is at work, or was cut off: then run it again, or `disarm`")
        if latch.name == "armed":
            if latch.code != "-":
                print("asked      a switch-off is asked for: it begins when no deploy or restart is at work")
            # A deploy since the arming may have changed the answer `arm` got.
            why = off.obstacle(paths)
            print("switch-off " + (f"WOULD REFUSE: {off.OBSTACLES[why]}" if why else "could be made now"))
        kept = off.aside(paths, latch)
        if os.path.exists(kept):
            print(f"moved to   {kept}")
    print("backups    " + {None: "can't tell: the server doesn't run", True: "on in the running server",
                          False: "off in the running server"}[off.process(paths)[1]])
    for unit in (WATCH_UNIT, PATH_UNIT, SERVER):
        print(f"{unit:29}{(show(unit, 'ActiveState') or {'ActiveState': '?'})['ActiveState']}")
    # The watcher's own word, from files it can write as it likes: numbers only, never text.
    for name in ("base", "state"):
        try:
            d = own_word(paths, name)
            if name == "base":
                print("usual      " + numbers(d) + f", over {float(d['hours']):.1f} h")
            elif latch and d.get("arming") == latch.arming:
                print("last hour  " + numbers(d["hour"]))
                print("last ping  " + (ago(float(d["last_ping"])) if float(d["last_ping"]) > 0 else "none yet"))
                print("sites      " + (f"{len(d['answered'])} answered at the start: rule D watches those"
                                       if d["answered"] else "none answered yet: rule D is off"))
                if d.get("doubt") is True:
                    print("DOUBT      a line like a panic's that can't be shown to be the server's: look, then disarm and arm")
        except UNREADABLE:
            print(f"{name:11}nothing readable")


def numbers(d):
    return ", ".join(f"{k} {float(d[k]):g}" for k in ("wakes", "wake", "slow", "failed", "forced"))


def main(argv, paths):
    try:
        if os.geteuid() != 0:
            raise Refused("run it with sudo")
        if len(argv) == 3 and argv[0] == "baseline":
            return as_watcher("baseline", str(utc(argv[1])), str(utc(argv[2])))
        if len(argv) == 1 and argv[0] in ("arm", "disarm", "status"):
            {"arm": arm, "disarm": disarm, "status": status}[argv[0]](paths)
            return 0
        say(__doc__.strip())
        return 2
    except (Refused, OSError) as e:
        say(f"{argv[0] if argv else 'jkbase-backup-watch'}: {e}")
        return 1


if __name__ == "__main__":
    os.umask(0o022)
    sys.exit(main(sys.argv[1:], Paths()))
