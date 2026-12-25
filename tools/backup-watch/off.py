#!/usr/bin/python3 -I
"""Switches the off-server backups off, and nothing else (docs/backup-watch.md). Root's oneshot,
started by jkbase-backup-off.path when the watcher's request is there.

The request is all it takes from the watcher, and of that only whether it is one of the fixed codes.
It goes at most once per arming: the latch leaves `armed` before anything is changed, and only a
person's command puts it back. Killed halfway, it goes on where it was; the server is restarted
once at most even so.

A deploy and this keep apart by one lock, held by a deploy from before its build until the API
answers, and here from the last look until the API answers. Whoever comes second waits. What was
asked before a deploy ended is put aside: the watcher judges the new server.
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
from common import (CODES, ENDS, GOING, KEY, SERVER, URGENT, Latch, Paths, healthy,  # noqa: E402
                    read_latch, run, say, show)

FRESH = 300  # as UPGRADE_FLAG_FRESHNESS_SECS in the server's shutdown.rs
DEPLOY_WAIT = 2 * 3600
BUILD_WAIT = 300
API_WAIT = 600  # with BUILD_WAIT and the stop, less than a deploy waits for the lock
STEP = 5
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
    """Set the latch if it is in one of the states `allowed` (names, or a whole Latch). The one way
    it ever changes, so a `disarm` and a switch-off that begins can't both have it."""
    fd = os.open(paths.latch_lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        now = read_latch(paths)
        if isinstance(allowed, Latch):
            ok = now is not None and str(now) == str(allowed)
        else:
            ok = (now.name if now else None) in allowed
        if ok:
            write(paths.latch, str(new))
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

def process(paths):
    """The running server's (pid, are backups on in it?), or (0, None) if none runs. Asked of the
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
    return int(pid), (any(v.startswith(KEY.encode() + b"=") for v in env)
                      or any(a.split(b"=")[0] == b"--backup-config" for a in args))


def set_elsewhere(paths, dropins):
    """Is the setting made outside the drop-in? `dropins`: look at what systemd loaded too, which
    only says so once the drop-in is gone. Can't tell counts as yes."""
    s = show(SERVER, "Environment", "ExecStart")
    if s is None or "--backup-config" in s["ExecStart"]:
        return True
    if dropins and re.search(rf"(^|[\s\"']){KEY}=", s["Environment"]):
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
                if any(re.match(rf"\s*{KEY}\s*=", x) for x in f):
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


def obstacle(paths):
    """Why the backups can't be switched off by moving the drop-in and restarting, or None."""
    if not dropin_is_plain(paths.backup_conf):
        return "dropin"
    if set_elsewhere(paths, dropins=False):
        return "elsewhere"
    pid, _ = process(paths)
    if pid and not same_program(paths, pid):
        return "program"
    return None


OBSTACLES = {
    "dropin": "the backup drop-in isn't there, or holds more than the backup setting",
    "elsewhere": "the backup setting is made somewhere else too",
    "program": "the server program on disk isn't the one that runs",
}


# --- keeping apart from deploys and builds ---

def take_restart_lock(paths):
    """(the lock's fd or None, had it to wait?)"""
    fd = os.open(paths.restart_lock, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    end, waited = time.monotonic() + DEPLOY_WAIT, False
    while True:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return fd, waited
        except BlockingIOError:
            if not waited:
                say("a deploy is at work: waiting for it")
            waited = True
            if time.monotonic() > end:
                os.close(fd)
                return None, True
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

def end(paths, latch, name, detail="-", code=None):
    move_latch(paths, latch, Latch(name, latch.arming, code or latch.code, detail))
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
    with open(aside(paths, latch), encoding="utf-8") as f:
        write(paths.backup_conf, f.read())
    os.unlink(aside(paths, latch))


def reload_units():
    if run(["systemctl", "daemon-reload"], 120)[0] != 0:
        raise RuntimeError("daemon-reload")


def restart(paths):
    """As a deploy does: the flag makes the server leave the tenants' VMs to its successor."""
    with contextlib.suppress(FileNotFoundError):
        os.unlink(paths.upgrading)
    write(paths.upgrading, f"{int(time.time())}\nbackup-off\n")
    run(["systemctl", "restart", SERVER], 400)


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
        reload_units()
        # Again, now that systemd has forgotten the drop-in, and a deploy may have been in between.
        pid, on = process(paths)
        why = ("elsewhere" if set_elsewhere(paths, dropins=True)
               else "program" if pid and not same_program(paths, pid) else None)
        if why:
            say(OBSTACLES[why])
            if os.path.exists(aside(paths, latch)):
                put_back(paths, latch)
            reload_units()
            return end(paths, latch, "refused", why)
        s = show(SERVER, "InvocationID") or {}
        if on is not False:  # False after a reboot in between: off already
            now = Latch("restarting", latch.arming, latch.code, s.get("InvocationID") or "none")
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
    if latch is None or latch.name in ENDS:
        clear(paths)
        say("not armed: nothing done")
        return 0
    code = read_request(paths)
    if latch.name == "armed" and code is None:
        clear(paths)
        say("nothing asked that is known here: nothing done")
        return 0
    lock, waited = take_restart_lock(paths)
    try:
        while lock is not None and latch.name != "restarting" and deploy_flag(paths):
            if not waited:
                say("a restart is going on: waiting for it")
            waited = True
            time.sleep(STEP)
        # Again: it may have been disarmed meanwhile.
        latch = read_latch(paths)
        if latch is None or latch.name in ENDS or lock is None or (latch.name == "armed" and waited):
            if latch is None or latch.name not in GOING:
                clear(paths)
            say("put aside, nothing done: " + ("not armed any more" if latch and latch.name in ENDS
                                               else "the watcher judges anew"))
            return 0
        if latch.name == "armed":
            if process(paths)[1] is False:
                end(paths, latch, "already-off", code=code)
                return 0
            why = obstacle(paths)
            if why:
                say(OBSTACLES[why])
                end(paths, latch, "refused", why, code)
                return 1
            # First, so that there is no moment in which this is cut off and never started again.
            write(paths.unfinished, "")
            firing = Latch("firing", latch.arming, code)
            if not move_latch(paths, latch, firing):
                clear(paths)
                say("disarmed at the last moment: nothing done")
                return 0
            latch = firing
            say(f"switching the backups off ({code})")
        go(paths, latch)
        return 0 if read_latch(paths).name == "done" else 1
    finally:
        if lock is not None:
            os.close(lock)


if __name__ == "__main__":
    os.umask(0o022)
    sys.exit(switch_off(Paths()))
