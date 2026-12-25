#!/usr/bin/python3 -I
"""Switches the off-server backups off, and nothing else (docs/backup-watch.md). Root's oneshot,
started by jkbase-backup-off.path when the watcher's request is there.

The request is all it takes from the watcher, and of that only whether it is one of the fixed codes.
It goes at most once per arming: the latch leaves `armed` before anything is changed, and only a
person's command puts it back. Killed halfway, it goes on where it was; the server is restarted
once at most even so.

A deploy and this keep apart by one lock, held by a deploy from before its build until the API
answers, and here from the last look until the API answers. Whoever comes second waits. A request
that had to wait stands, unless somebody restarted the server meanwhile: then the watcher judges the
new one. A deploy that dies, or fails before its restart, changes nothing about the harm.
"""
import contextlib
import fcntl
import filecmp
import os
import re
import stat
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
from common import (CODES, FLAG, KEY, LIVE, SERVER, TIER_FLAG, TIER_KEY, URGENT, Latch,  # noqa: E402
                    Paths, healthy, read_latch, run, say, show)

FRESH = 300  # as UPGRADE_FLAG_FRESHNESS_SECS in the server's shutdown.rs
DEPLOY_WAIT = 2 * 3600
BUILD_WAIT = 300
RESTART_WAIT = 400
API_WAIT = 600
STEP = 5
RELOADS, RELOAD_WAIT, RELOAD_PAUSE = 3, 60, 10
# Only this may be in the drop-in: moving it aside must take away nothing else.
SETTING = re.compile(rf"Environment={KEY}=[^\s\\\"'%]+|Environment=\"{KEY}=[^\s\\\"'%]+\"")
HARMLESS = re.compile(r"\s*|\[Service\]|[#;].*[^\\]|[#;]")


def write(path, text, mode=0o644):
    """Whole or not at all, and there after a power cut."""
    tmp = path + ".new"
    with contextlib.suppress(FileNotFoundError):
        os.unlink(tmp)
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, mode)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        os.fchmod(f.fileno(), mode)
        f.write(text)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)
    sync_dir(os.path.dirname(path))


def sync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def move_latch(paths, allowed, new):
    """Set the latch if it is in one of the states `allowed` (names, or a whole Latch); None takes it
    away, which needs no room on the disk. The one way it ever changes, so a `disarm` and a switch-off
    that begins can't both have it."""
    fd = os.open(paths.latch_lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        now = read_latch(paths)
        if isinstance(allowed, Latch):
            ok = now is not None and str(now) == str(allowed)
        else:
            ok = (now.name if now else None) in allowed
        if ok and new:
            write(paths.latch, str(new))
        elif ok and now:
            os.unlink(paths.latch)
            sync_dir(paths.off)
        return ok
    finally:
        os.close(fd)


def read_request(paths):
    """The code asked for, or None. The directory is the watcher's, so it may be anything at all: a
    link, a pipe, a gigabyte."""
    try:
        fd = os.open(paths.request, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_NOCTTY)
    except OSError:
        return None
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None
        said = os.read(fd, 32)
    except OSError:
        return None
    finally:
        os.close(fd)
    return next((c for c in CODES if said == c.encode() + b"\n"), None)


def clear(paths):
    """Nothing is asked, nothing is unfinished: the path unit has nothing to start this for."""
    try:
        os.unlink(paths.request)
    except FileNotFoundError:
        pass
    except OSError:
        # Someone made it a directory. Moved out of the way, never walked through.
        with contextlib.suppress(OSError):
            os.rename(paths.request, f"{paths.request}.odd-{time.time_ns()}")
    with contextlib.suppress(FileNotFoundError):
        os.unlink(paths.unfinished)


# --- the server ---

def process(paths, key=KEY, flag=FLAG):
    """The running server's (pid, has it the setting?), or (0, None) if none runs. Asked of the
    process: a setting that is gone from the files is still on in a server started before."""
    s = show(SERVER, "MainPID")
    pid = s["MainPID"] if s else "0"
    if not pid.isdigit() or pid == "0":
        return 0, None
    try:
        with open(f"{paths.proc}/{pid}/environ", "rb") as f:
            env = f.read().split(b"\0")
        with open(f"{paths.proc}/{pid}/cmdline", "rb") as f:
            args = f.read().split(b"\0")
    except OSError:
        return 0, None
    return int(pid), (any(v.startswith(key.encode() + b"=") for v in env)
                      or any(a.split(b"=")[0] == flag.encode() for a in args))


def invocation():
    """Which run of the server this is, or `none`."""
    s = show(SERVER, "InvocationID") or {}
    return s["InvocationID"] if re.fullmatch(r"[0-9a-z]{1,64}", s.get("InvocationID", "")) else "none"


def replaced(before):
    """Did somebody restart the server since the run `before`, or stop it? A start by systemctl sets
    the count to 0; systemd's own, after a crash, adds to it, and is no reason to forget the harm."""
    s = show(SERVER, "InvocationID", "NRestarts", "ActiveState")
    return s is not None and (s["ActiveState"] == "inactive"
                              or (s["InvocationID"] not in ("", before) and s["NRestarts"] == "0"))


def set_in_files(paths, key, flag, loaded=True):
    """Is the setting made anywhere but in the backup drop-in? `loaded`: count what systemd has loaded
    too, which holds the drop-in's as long as that is there. Can't tell counts as yes."""
    s = show(SERVER, "Environment", "ExecStart", "FragmentPath", "DropInPaths")
    if s is None or flag in s["ExecStart"]:
        return True
    if loaded and re.search(rf"(^|[\s\"']){key}=", s["Environment"]):
        return True
    # The unit's own files, and drop-ins systemd wasn't told of yet: a restart would read them all.
    units = {s["FragmentPath"], *s["DropInPaths"].split()}
    try:
        units |= {f"{paths.dropins}/{n}" for n in os.listdir(paths.dropins) if n.endswith(".conf")}
        for name in units - {"", paths.backup_conf}:
            with open(name, encoding="utf-8", errors="replace") as f:
                if any(key in x and not re.match(r"\s*[#;]", x) for x in f):
                    return True
    except OSError:
        return True
    rc, files = run(["systemctl", "show", SERVER, "--property=EnvironmentFiles", "--value"], 30)
    if rc != 0:
        return True
    for line in files.splitlines():
        name = re.sub(r" \(ignore_errors=(yes|no)\)$", "", line)
        if not name:
            continue
        try:
            with open(name, encoding="utf-8", errors="replace") as f:
                if any(re.match(rf"\s*{key}\s*=", x) for x in f):
                    return True
        except FileNotFoundError:
            continue
        except OSError:
            return True
    return False


def same_program(paths, pid):
    """Is what a restart would start what runs now? A build left there by a deploy that failed was
    never let through, and starting it may be a step that can't be undone."""
    s = show(SERVER, "ExecStart")
    found = re.findall(r"\{ path=(/[^;]*) ; ", s["ExecStart"]) if s else []
    if len(found) != 1:
        return False
    try:
        return filecmp.cmp(f"{paths.proc}/{pid}/exe", found[0], shallow=False)
    except OSError:
        return False


def dropin_is_plain(path):
    try:
        if not stat.S_ISREG(os.lstat(path).st_mode):
            return False
        with open(path, encoding="utf-8") as f:
            lines = f.read().split("\n")
    except (OSError, UnicodeDecodeError):
        return False
    return (any(SETTING.fullmatch(x) for x in lines)
            and all(SETTING.fullmatch(x) or HARMLESS.fullmatch(x) for x in lines))


def obstacle(paths, moved=False):
    """Why the backups can't be switched off by moving the drop-in and restarting, or None. `moved`:
    it is gone already, and systemd knows."""
    if not moved and not dropin_is_plain(paths.backup_conf):
        return "dropin"
    if process(paths, TIER_KEY, TIER_FLAG)[1] or set_in_files(paths, TIER_KEY, TIER_FLAG):
        return "tier"
    if set_in_files(paths, KEY, FLAG, loaded=moved):
        return "elsewhere"
    pid, _ = process(paths)
    if pid and not same_program(paths, pid):
        return "program"
    return None


OBSTACLES = {
    "dropin": "the backup drop-in isn't there, or holds more than the backup setting",
    "tier": "the slow tier is configured, and reads its keys from the backup setting: without it every "
            "object moved there would be unreadable",
    "elsewhere": "the backup setting is made somewhere else too",
    "program": "the server program on disk isn't the one that runs",
}
# How a switch-off that began can end badly.
FAULTS = {
    "reload": "systemd didn't reload its units: the drop-in is back, and backups are still on",
    "api": "the API didn't answer after the restart",
    "still-on": "backups are still on after the restart",
}


# --- keeping apart from deploys and builds ---

def take_restart_lock(paths, during_restart=False):
    """The lock's fd, once no deploy has it and, but for a switch-off that has begun its own restart,
    none restarts without it. None: not within DEPLOY_WAIT."""
    fd = os.open(paths.restart_lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    end, held, said = time.monotonic() + DEPLOY_WAIT, False, False
    while True:
        if not held:
            with contextlib.suppress(BlockingIOError):
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                held = True
        if held and (during_restart or not deploy_flag(paths)):
            return fd
        if not said:
            say("a deploy or a restart is at work: waiting for it")
        said = True
        if time.monotonic() > end:
            os.close(fd)
            return None
        time.sleep(STEP)


def deploy_flag(paths):
    """Is there a fresh `.upgrading`? With the lock held, that is a restart by a script that doesn't
    know the lock."""
    try:
        fd = os.open(paths.upgrading, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as f:
            return abs(time.time() - int(f.read(64).split(b"\n")[0])) < FRESH
    except (OSError, ValueError):
        return False


def building(paths):
    """Is there anything of a build that a restart would lose? Can't tell counts as yes."""
    def names(path):
        with os.scandir(path) as d:
            return [e for e in d]

    try:
        with open(paths.build_cgroup + "/cgroup.events", encoding="ascii") as f:
            if "populated 0" not in f.read().split("\n"):
                return True
        with contextlib.suppress(FileNotFoundError):
            for project in names(paths.data + "/builds"):
                if project.is_dir(follow_symlinks=False) and names(project.path):
                    return True
        with contextlib.suppress(FileNotFoundError):
            for project in names(paths.data + "/hosting"):
                if not project.is_dir(follow_symlinks=False):
                    continue
                for e in names(project.path):
                    if e.name.startswith(".staging") and time.time() - e.stat(follow_symlinks=False).st_ctime < 3600:
                        return True
    except OSError:
        return True
    return False


# --- the switch-off ---

def end(paths, latch, name, detail="-"):
    move_latch(paths, latch, Latch(name, latch.arming, latch.code, detail))
    clear(paths)
    say(f"switch-off: {name}" + (f" ({detail})" if detail != "-" else ""))


def aside(paths, latch):
    return f"{paths.off}/95-backups.conf.{latch.arming}"


def put_aside(paths, latch):
    """Copied, then removed: the two places may be on different file systems."""
    try:
        with open(paths.backup_conf, encoding="utf-8") as f:
            text = f.read()
    except FileNotFoundError:
        return  # by this, before it was cut off
    write(aside(paths, latch), text, 0o600)
    os.unlink(paths.backup_conf)
    sync_dir(paths.dropins)


def put_back(paths, latch):
    if not os.path.exists(aside(paths, latch)):
        return
    with open(aside(paths, latch), encoding="utf-8") as f:
        write(paths.backup_conf, f.read())
    os.unlink(aside(paths, latch))


def reload_units():
    """False if systemd wouldn't. Not left to the path unit's next start: that comes at once, and a few
    of those are all it makes."""
    for n in range(RELOADS):
        if n:
            time.sleep(RELOAD_PAUSE)
        if run(["systemctl", "daemon-reload"], RELOAD_WAIT)[0] == 0:
            return True
    return False


def restart(paths):
    """As a deploy does: the flag makes the server leave the tenants' VMs to its successor."""
    with contextlib.suppress(FileNotFoundError):
        os.unlink(paths.upgrading)
    write(paths.upgrading, f"{int(time.time())}\nbackup-off\n")
    run(["systemctl", "restart", SERVER], RESTART_WAIT)


def drop_own_flag(paths):
    """A flag left behind would make a later stop skip putting the VMs to sleep."""
    try:
        fd = os.open(paths.upgrading, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as f:
            ours = f.read(64).endswith(b"\nbackup-off\n")
        if ours:
            os.unlink(paths.upgrading)
    except FileNotFoundError:
        pass


def go(paths, latch):
    """From `firing` or `restarting` to an end."""
    if latch.name == "firing":
        if latch.code not in URGENT:
            until = time.monotonic() + BUILD_WAIT
            # Not longer: a tenant who keeps building mustn't keep the harm going.
            while building(paths) and time.monotonic() < until:
                time.sleep(STEP)
        put_aside(paths, latch)
        if not reload_units():
            put_back(paths, latch)
            say(FAULTS["reload"])
            # One that only took too long may have been done, without the drop-in.
            if not reload_units():
                say("systemd didn't reload its units: do it before the next restart")
            return end(paths, latch, "failed", "reload")
        # Again, now that systemd has forgotten the drop-in, and builds may have taken minutes.
        why = obstacle(paths, moved=True)
        if why:
            say(OBSTACLES[why])
            put_back(paths, latch)
            if not reload_units():
                say("systemd didn't reload its units: do it before the next restart")
            return end(paths, latch, "refused", why)
        if process(paths)[1] is not False:  # False after a reboot in between: off already
            now = Latch("restarting", latch.arming, latch.code, invocation())
            if not move_latch(paths, latch, now):
                raise RuntimeError("the latch changed underneath")
            latch = now
            restart(paths)
    else:
        # Cut off around the restart. Only if the very same server still runs, with nothing asked
        # of it, was the restart never begun.
        s = show(SERVER, "InvocationID", "ActiveState") or {}
        rc, job = run(["systemctl", "show", SERVER, "--property=Job", "--value"], 30)
        if (s.get("InvocationID"), s.get("ActiveState")) == (latch.detail, "active") and rc == 0 and not job.strip("0\n"):
            restart(paths)
    until = time.monotonic() + API_WAIT
    while not (up := healthy()) and time.monotonic() < until:
        time.sleep(1)
    drop_own_flag(paths)
    if not up:
        return end(paths, latch, "failed", "api")
    if process(paths)[1] is not False:
        return end(paths, latch, "failed", "still-on")
    end(paths, latch, "done")


def switch_off(paths):
    latch = read_latch(paths)
    if latch is None or latch.name not in LIVE:
        clear(paths)
        say("not armed: nothing done")
        return 0
    if latch.name == "armed" and latch.code == "-":
        code = read_request(paths)
        if code is None:
            clear(paths)
            say("nothing asked that is known here: nothing done")
            return 0
        # Kept before any wait, which may be cut off or come more than once: of which run it was asked.
        asked = Latch("armed", latch.arming, code, invocation())
        if not move_latch(paths, latch, asked):
            say("the latch changed at the last moment: looking again")
            return 0
        latch = asked
    lock = take_restart_lock(paths, during_restart=latch.name == "restarting")
    try:
        if lock is None:
            # Mostly a deploy that hangs. What it left half done is no server to restart; and the
            # alarm has been ringing since the request.
            say("still not free: the request stands, and the wait begins again")
            return 0
        # Again: it may have been disarmed meanwhile, or armed anew.
        now = read_latch(paths)
        if now is None or now.name not in LIVE:
            clear(paths)
            say("not armed any more: nothing done")
            return 0
        if str(now) != str(latch):
            say("armed anew meanwhile: looking again")
            return 0
        if latch.name == "armed" and replaced(latch.detail):
            clear(paths)
            move_latch(paths, latch, Latch("armed", latch.arming))
            say("put aside: somebody restarted or stopped the server meanwhile, and the watcher judges anew")
            return 0
        if latch.name == "armed":
            if process(paths)[1] is False:
                end(paths, latch, "already-off")
                return 0
            why = obstacle(paths)
            if why:
                say(OBSTACLES[why])
                end(paths, latch, "refused", why)
                return 1
            # First, so that there is no moment in which this is cut off and never started again.
            write(paths.unfinished, "")
            firing = Latch("firing", latch.arming, latch.code)
            if not move_latch(paths, latch, firing):
                clear(paths)
                say("disarmed at the last moment: nothing done")
                return 0
            latch = firing
            say(f"switching the backups off ({latch.code})")
        go(paths, latch)
        return 0 if read_latch(paths).name == "done" else 1
    finally:
        if lock is not None:
            os.close(lock)


if __name__ == "__main__":
    os.umask(0o022)
    sys.exit(switch_off(Paths()))
