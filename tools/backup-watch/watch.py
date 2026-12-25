#!/usr/bin/python3 -I
"""Watches the platform while a first round of backups runs, and asks for the backups to be switched
off when the round harms it (docs/backup-watch.md). Runs as its own user; it can do nothing but ask.

  watch.py run                          the service, while armed
  watch.py baseline <from> <until>      the usual hours, before backups were on (epoch seconds)
  watch.py ready                        can it judge at all? 0 yes, 3 no baseline, 4 no API, 5 no journal,
                                        6 no sign of life in it

STOP:
  A at once   the API misses 3 probes a minute apart | the server restarted by itself | a panic
  B 60 min    failed wakes >= 4 and > 3x the usual hour | forced stops at sleep >= 3 and > 3x the usual;
              a project counts twice an hour at most, so one broken app is never enough
  C twice in a row (20 min apart at least), with 8 wakes or more in the hour:
              median wake > 5 s and > 2x usual | more than a quarter over 20 s, and > 2x usual
  D           a site that answered at the start doesn't within 120 s, twice

The journal carries text tenants chose. So: only lines the server's process wrote, only whole ones
in its own frame, only known messages, and of those only the project's id, as a key. No line's text
is logged, stored or handed to a command.
"""
import collections
import json
import os
import re
import statistics
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.realpath(__file__)))
from common import (CODES, ENDS, GOING, PATH_UNIT, SERVER, Paths, healthy, read_latch, run,  # noqa: E402
                    say, show)

HOUR = 3600
TICK = 60  # seconds between probes of the API
JUDGE = 600  # between looks at the last hour
PING = 600
SITES = 7200  # between visits to the sites
AGAIN = 300  # until a site that didn't answer is asked once more
GRACE = 600  # for the API to come back after a planned restart: what a deploy waits at most
SITE_WAIT = 120
BASELINE_MAX = 48 * HOUR
BEAT_MAX = 900  # without the server's sign of life; it logs one every 5 minutes (log_lines.rs)
RETRY = 45  # a visitor whose client gave up tries again within this long: still the same visit
WAKE_MAX = 300  # an "awake" longer after the last attempt isn't that attempt's: it was abandoned
PER_PROJECT = 2  # of what one project adds to rule B in an hour
CHUNK = 600  # a baseline is read in windows this long, with a pause between

DIM, OFF, ITALIC = r"\x1b\[2m", r"\x1b\[0m", r"\x1b\[3m"
# tracing's frame, colours and all. The server writes one event as one line (log_lines.rs), so
# nothing a tenant wrote is ever where a line begins.
FRAME = re.compile(DIM + r"\d{4}-\d\d-\d\dT[\d:.]+Z" + OFF + r" \x1b\[3[1-5]m *(ERROR|WARN|INFO)" + OFF
                   + " " + DIM + r"jkbase_[a-z0-9_:]+" + OFF + DIM + ":" + OFF + " (.*)", re.S)
FIELD = re.compile(" " + ITALIC + "project" + OFF + DIM + "=" + OFF + r"([\w.-]{1,128})(?= |$)", re.A)
# Rust's own report of a panic has no frame. Its thread id is what a forger can't know.
PANIC = re.compile(r"thread '(.{0,200}?)' (?:\((\d{1,10})\) )?panicked at ")
# rule.test.py checks that each is still in the server's source.
MESSAGES = {
    "waking hibernated project": ("INFO", "waking"),
    "VM awake": ("INFO", "awake"),
    "failed to wake project": ("ERROR", "failed"),
    "refusing wake: over quota": ("INFO", "refused"),
    "refusing wake: rate limited": ("INFO", "refused"),
    "refusing wake: project has no deployment": ("INFO", "refused"),
    "agent unreachable/wedged (or a mail VM not ready), force-stopping instead of hibernating": ("WARN", "forced"),
    "hibernate failed, force-stopping": ("ERROR", "forced"),
    "background loop PANICKED; restarting": ("ERROR", "panic"),
    "still logging": ("INFO", "beat"),
}
MATCH = [f"_SYSTEMD_UNIT={SERVER}", "_COMM=jkbase-server", "_UID=0"]
JOURNAL = ["journalctl", "--quiet", "--no-pager", "--all", "--output=json",
           "--output-fields=MESSAGE,_PID,_LINE_BREAK"]
ADDRESS = re.compile(r"https://[A-Za-z0-9.-]+(:\d{1,5})?/[A-Za-z0-9/_.-]+")
HOST = re.compile(r"(?=.{1,253}$)[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+")
CURSOR = re.compile(r"[A-Za-z0-9=;]{1,300}")


class Lines:
    """The server's journal entries, one at a time, as (time, kind, project)."""

    def __init__(self, proc="/proc"):
        self.proc = proc
        self.framed = 0
        self.cut = False  # journald broke the last line itself: what follows is its rest

    def read(self, e):
        t, pid = int(e["__REALTIME_TIMESTAMP"]) / 1e6, e.get("_PID")
        rest, self.cut = self.cut, "_LINE_BREAK" in e
        m = e.get("MESSAGE")
        if rest or m is None:
            return t, None, None
        # journalctl gives anything with a colour in it as a list of bytes.
        line = m if isinstance(m, str) else bytes(m).decode("utf-8", "replace")
        f = FRAME.fullmatch(line)
        if not f:
            p = PANIC.match(line)
            return t, p and ("panic" if self.live(pid, p[2], p[1]) else "doubt"), None
        self.framed += 1
        text, sep, _ = f[2].partition(" \x1b[3m")
        level, kind = MESSAGES.get(text, (None, None))
        if level != f[1]:
            return t, None, None
        project = FIELD.match(f[2], len(text)) if sep else None
        if kind in ("waking", "awake") and not project:
            return t, None, None
        return t, kind, project and project[1]

    def live(self, pid, tid, name):
        """Is this a thread of the server, by that name?"""
        if not (tid and isinstance(pid, str) and pid.isdigit()):
            return False
        try:
            with open(f"{self.proc}/{pid}/task/{tid}/comm", "rb") as f:
                comm = f.read(64).rstrip(b"\n")
        except OSError:
            return False
        return name == "<unnamed>" or comm == name.encode()[:15]


class Window:
    """What happened, by kind; of the last hour once trimmed."""

    def __init__(self):
        self.waking = {}  # project: (first attempt of this visit, last one)
        self.wakes = collections.deque(maxlen=50000)
        self.failed = collections.deque(maxlen=50000)
        self.forced = collections.deque(maxlen=50000)

    def add(self, t, kind, project):
        if kind == "waking":
            # What a visitor waited, however often their client asked. But a wake nobody waited for
            # to the end has no "awake", and isn't the next visitor's.
            first, last = self.waking.get(project, (t, t))
            self.waking[project] = (first if t - last <= RETRY else t, t)
        elif kind == "awake" and project in self.waking:
            first, last = self.waking.pop(project)
            if t - last <= WAKE_MAX:
                self.wakes.append((t, t - first))
        elif kind in ("failed", "refused"):
            self.waking.pop(project, None)
            if kind == "failed":
                self.failed.append((t, project))
        elif kind == "forced":
            self.forced.append((t, project))

    def trim(self, since):
        for q in (self.wakes, self.failed, self.forced):
            while q and q[0][0] < since:
                q.popleft()
        self.waking = {p: (first, last) for p, (first, last) in self.waking.items() if last >= since}

    def sums(self, since=None):
        """Of one hour; or of all the hours from `since`, a project's share limited in each."""
        def many(events):
            n = collections.Counter((re.sub(r"\.(db|mail)$", "", p or ""), since is not None and (t - since) // HOUR)
                                    for t, p in events)
            return sum(min(x, PER_PROJECT) for x in n.values())

        took = [s for _, s in self.wakes]
        return {"wakes": len(took), "wake": round(statistics.median(took), 2) if took else 0,
                "slow": round(sum(s > 20 for s in took) / len(took), 3) if took else 0,
                "failed": many(self.failed), "forced": many(self.forced)}


def judge(now, usual, slow_before):
    """Rules B and C: (code or None, was this look slow?)."""
    hours = usual["hours"]
    slow = now["wakes"] >= 8 and (
        (now["wake"] > 5 and now["wake"] > 2 * usual["wake"])
        or (now["slow"] > 0.25 and now["slow"] > 2 * usual["slow"]))
    if now["failed"] >= 4 and now["failed"] > 3 * usual["failed"] / hours:
        return "failed", slow
    if now["forced"] >= 3 and now["forced"] > 3 * usual["forced"] / hours:
        return "forced", slow
    return ("slow" if slow and slow_before else None), slow


def answers(host):
    """Does the platform serve this site? By way of loopback, so no DNS and no way out is needed; a
    page the platform makes when an app can't be reached is no answer."""
    rc, out = run(["curl", "-q", "-sk", "--noproxy", "*", "-m", str(SITE_WAIT), "-o", "/dev/null",
                   "--limit-rate", "1M", "-w", "%{http_code}", "--connect-to", "::127.0.0.1:443",
                   f"https://{host}/"], SITE_WAIT + 20)
    if rc is None or not re.fullmatch(r"\d{3}", out):
        raise RuntimeError("curl")
    return out not in ("000", "502", "503", "504")


def write(path, text):
    tmp = path + ".new"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w", encoding="ascii") as f:
        f.write(text)
    os.replace(tmp, path)


def load(path):
    try:
        with open(path, encoding="ascii") as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


class Watcher:
    def __init__(self, paths, arming, credentials):
        self.paths, self.arming, self.credentials = paths, arming, credentials
        self.lock = threading.RLock()
        self.poke = threading.Event()
        self.base = load(paths.watch + "/base.json")
        self.lines = Lines(paths.proc)
        self.follower = None  # (process, since when)
        self.sites_down = None  # the epoch in which one failed twice
        self.epoch = 0  # goes up when the server is taken anew
        self.last_judged = time.time()
        self.next_ping = 0.0
        self.ping_failed = False
        self.window = Window()
        old = load(paths.watch + "/state.json") or {}
        old = old if old.get("arming") == arming else {}
        self.server = old.get("server")  # [invocation, automatic restarts]
        self.misses = 0
        self.grace = old.get("grace", 0)
        self.panic = old.get("panic", False)
        self.doubt = old.get("doubt", False)
        self.slow_at = old.get("slow_at")
        self.asked = old.get("asked")
        self.answered = old.get("answered")  # the sites that did at the start
        self.sites_ok = bool(self.answered)  # no pings before the first round of visits is over
        self.cursor = old.get("cursor")
        # A new arming reads back to the last sign of life, so that it soon shows if the journal gets here.
        self.read_to = old.get("read_to", time.time() - BEAT_MAX)
        self.beat = old.get("beat", 0.0)  # the server's last sign of life in the journal
        for q in ("wakes", "failed", "forced"):
            getattr(self.window, q).extend(map(tuple, old.get(q, [])))
        self.window.waking = old.get("waking", {})

    def save(self):
        with self.lock:
            w = self.window
            s = {"arming": self.arming, "server": self.server, "grace": self.grace, "panic": self.panic,
                 "doubt": self.doubt, "slow_at": self.slow_at, "asked": self.asked,
                 "answered": self.answered, "cursor": self.cursor, "read_to": self.read_to, "beat": self.beat,
                 "wakes": list(w.wakes), "failed": list(w.failed), "forced": list(w.forced),
                 "waking": w.waking, "follows": self.following(), "last_ping": self.next_ping - PING, "hour": w.sums()}
        write(self.paths.watch + "/state.json", json.dumps(s))

    # --- the journal, followed in a thread of its own: a panicking thread may be gone in seconds ---

    def follow_command(self):
        # What it missed while it was down, but never more than the hour that counts.
        if self.cursor and CURSOR.fullmatch(self.cursor) and self.read_to > time.time() - HOUR:
            start = f"--after-cursor={self.cursor}"
        else:
            start = f"--since=@{int(max(self.read_to, time.time() - HOUR))}"
        return [*JOURNAL, "--follow", "--no-tail", start, *MATCH]

    def take_line(self, text):
        try:
            entry = json.loads(text)
            t, kind, project = self.lines.read(entry)
            cursor = entry["__CURSOR"]
        except (ValueError, KeyError, TypeError):
            t, kind, project, cursor = self.read_to, "doubt", None, self.cursor
        with self.lock:
            self.cursor, self.read_to = cursor, t
            if t < int(self.arming) and kind != "beat":
                return  # from before the arming: no harm of this round's
            if kind == "panic":
                self.panic = True
                self.poke.set()
            elif kind == "doubt" and not self.doubt:
                self.doubt = True
                say("a line like a panic's that can't be shown to be the server's: no more pings, "
                    "a person must look")
            elif kind == "beat":
                self.beat = t
            elif kind:
                self.window.add(t, kind, project)

    def follow(self):
        while True:
            try:
                with subprocess.Popen(self.follow_command(), stdin=subprocess.DEVNULL,
                                      stdout=subprocess.PIPE, stderr=subprocess.DEVNULL) as p:
                    self.follower = (p, time.monotonic())
                    for text in p.stdout:
                        self.take_line(text)
            except OSError:
                pass
            self.follower = None
            say("the journal's reader ended; starting it again")
            time.sleep(10)

    def following(self):
        """Does the journal get here? A reader that runs isn't enough: it may be stuck, journald may be
        dropping lines, or the log may have another form or level."""
        f = self.follower
        return (bool(f) and f[0].poll() is None and time.monotonic() - f[1] > 5
                and time.time() - self.beat < BEAT_MAX)

    # --- the sites, visited one after another in a thread of their own: each may take minutes ---

    def visit(self, hosts, wait):
        """One round. True if it came to something: not if no site answers at the start, for then
        nothing would tell when they stop."""
        epoch = self.epoch
        if not self.answered:
            up = [h for h in hosts if answers(h)]
            if epoch != self.epoch:
                return False
            with self.lock:
                self.answered = up
            say(f"{len(up)} of {len(hosts)} sites answer at the start" + ("" if up else ": no pings until one does"))
            return bool(up)
        down = [h for h in self.answered if h in hosts and not answers(h)]
        if down:
            wait(AGAIN)
            if not all([answers(h) for h in down]):
                self.sites_down = epoch  # for tick(), which knows if the server was restarted
                self.poke.set()
        return True

    def visits(self, hosts):
        while True:
            try:
                done = self.sites_ok = self.visit(hosts, time.sleep)
            except Exception as e:  # noqa: BLE001 - whatever it is, the watcher can't judge
                done, self.sites_ok = False, False
                say(f"the sites couldn't be visited ({type(e).__name__})")
            time.sleep(SITES if done else TICK)

    # --- judging ---

    def take_anew(self, server, grace=0.0):
        """The server was restarted on purpose, or a deploy had it: what was before counts no more."""
        with self.lock:
            self.server, self.grace, self.misses = server, grace, 0
            self.panic, self.slow_at, self.sites_down = False, None, None
            self.window = Window()
            self.epoch += 1
            self.last_judged = time.time()

    def look(self, now):
        """One look: (code or None, could it judge and is all well?)."""
        s = show(SERVER, "ActiveState", "NRestarts", "InvocationID")
        off = show(PATH_UNIT, "ActiveState")
        well = bool(s and off and off["ActiveState"] == "active" and self.following() and self.sites_ok
                    and not self.doubt and self.base)
        state = s["ActiveState"] if s else ""
        if state == "inactive":
            return None, False  # somebody stopped it: nothing to judge, and nothing to start again
        if s and s["InvocationID"] and s["NRestarts"].isdigit():
            seen = [s["InvocationID"], int(s["NRestarts"])]
            if self.server is None:
                self.server = seen
            elif seen != self.server:
                # A start by systemctl sets the count back to 0; systemd's own adds to it.
                if seen[1] > 0 and (seen[1] > self.server[1] or seen[0] != self.server[0]):
                    return "restart", False
                self.take_anew(seen, now + GRACE)
                say("the server was restarted on purpose: going on from here")
        up = healthy()
        if up:
            self.misses, self.grace = 0, 0
        else:
            well = False
            # Being stopped, or stopped, is somebody's doing: a crash is `failed` or `activating`.
            if up is False and now >= self.grace and state != "deactivating":
                self.misses += 1
            if self.misses >= 3:
                return "api", False
        if self.panic:
            return "panic", False
        if up and self.sites_down is not None:
            if self.sites_down == self.epoch:
                return "site", False
            self.sites_down = None
        if now - self.last_judged >= JUDGE and self.base:
            with self.lock:
                self.window.trim(now - HOUR)
                sums = self.window.sums()
            before = self.slow_at is not None and now - self.slow_at >= 2 * JUDGE - 10
            code, slow = judge(sums, self.base, before)
            say("the last hour: " + json.dumps(sums) + (" SLOW" if slow else ""))
            if code:
                return code, False
            self.slow_at = (self.slow_at or now) if slow else None
            self.last_judged = now
        return None, well

    def ask(self, code):
        assert code in CODES
        self.asked = code
        self.save()
        write(self.paths.request, code + "\n")
        say(f"STOP ({code}): asked for the backups to be switched off")

    def ping(self):
        """Tell the alarm all is well. By curl's stdin: an argument is there for all to see."""
        try:
            with open(self.credentials + "/alarm-url", encoding="ascii") as f:
                url = f.read(1000).strip()
        except (OSError, UnicodeDecodeError):
            url = ""
        rc = None
        if ADDRESS.fullmatch(url):
            rc, _ = run(["curl", "-q", "-K", "-"], 20, f'url = "{url}"\nproto = "=https"\nnoproxy = "*"\n'
                        'silent\nfail\nmax-time = 10\noutput = "/dev/null"\n')
        if rc != 0 and not self.ping_failed:
            say("the alarm's address didn't take a ping (or is no address); trying on")
        self.ping_failed = rc != 0
        return rc == 0

    def tick(self):
        """False: nothing left to watch."""
        latch = read_latch(self.paths)
        if latch and (latch.name in ENDS or latch.arming != self.arming):
            say(f"not armed any more ({latch.name}): done")
            return False
        if self.asked:
            if latch is None or latch.name in GOING or os.path.lexists(self.paths.request):
                return True
            # Put aside: somebody restarted the server. look() sees that for itself and forgets what
            # was before; if it isn't so, what was judged still stands, and is asked again.
            say("the request was put aside: looking again")
            self.asked = None
        now = time.time()
        code, well = self.look(now)
        if latch and latch.name == "arming":
            # Nothing can be asked yet, and nothing is lost: look() says a harm again until it is.
            self.save()
            return True
        if code:
            self.ask(code)
            return True
        if well and latch and now >= self.next_ping and self.ping():
            self.next_ping = now + PING
        self.save()
        return True

    def run(self, hosts):
        threading.Thread(target=self.follow, daemon=True).start()
        if hosts:
            threading.Thread(target=self.visits, args=(hosts,), daemon=True).start()
        else:  # rule D is off: no visit to wait for
            self.sites_ok = True
        while True:
            start = time.monotonic()
            self.poke.clear()
            try:
                if not self.tick():
                    return
            except Exception as e:  # noqa: BLE001 - no judgement, so no ping; and on
                say(f"this look came to nothing ({type(e).__name__})")
            # Poked, it looks at once, but a probe of the API is never sooner than a minute after
            # the last: three misses must be three minutes.
            self.poke.wait(max(0, TICK - (time.monotonic() - start)))
            if self.poke.is_set() and not self.panic:
                time.sleep(max(0, TICK - (time.monotonic() - start)))


def read_hosts(path):
    with open(path, encoding="ascii") as f:
        hosts = [line.strip() for line in f if line.strip() and not line.startswith("#")]
    if not all(HOST.fullmatch(h) for h in hosts):
        raise ValueError("a line of the list of sites is no host name")
    return list(dict.fromkeys(hosts))


def baseline(paths, since, until, pause=1.0):
    """The usual hours. One long read, so in short windows and behind everybody else's I/O."""
    if not HOUR <= until - since <= BASELINE_MAX or until > time.time():
        say("the baseline takes 1 to 48 hours that are over")
        return 2
    lines, window = Lines(paths.proc), Window()
    for start in range(since, until, CHUNK):
        end = min(start + CHUNK, until)
        rc, out = run(["ionice", "-c3", "nice", *JOURNAL, f"--since=@{start}", f"--until=@{end}", *MATCH], 600)
        if rc is None or (rc != 0 and out):
            say("the journal couldn't be read")
            return 5
        for text in filter(None, out.split("\n")):  # not splitlines(): a tenant's U+2028 is no end
            t, kind, project = lines.read(json.loads(text))
            if kind and t < end:
                window.add(t, kind, project)
        time.sleep(pause)
    if not lines.framed:
        say("not one line in the server's own form in those hours: nothing to compare with")
        return 3
    base = {**window.sums(since), "hours": (until - since) / HOUR, "since": since, "until": until}
    write(paths.watch + "/base.json", json.dumps(base))
    print(json.dumps(base))
    return 0


def ready(paths):
    base = load(paths.watch + "/base.json")
    if not base or not base.get("hours"):
        return 3
    if not healthy():
        return 4
    rc, out = run([*JOURNAL, f"--since=@{int(time.time()) - BEAT_MAX}", *MATCH], 60)
    if rc != 0 or not out.strip():
        return 5
    lines = Lines(paths.proc)
    return 0 if any([lines.read(json.loads(x))[1] == "beat" for x in out.split("\n") if x]) else 6


def main(argv):
    paths = Paths()
    os.umask(0o077)
    if argv == ["ready"]:
        return ready(paths)
    if len(argv) == 3 and argv[0] == "baseline" and argv[1].isdigit() and argv[2].isdigit():
        return baseline(paths, int(argv[1]), int(argv[2]))
    if argv != ["run"]:
        say(__doc__)
        return 2
    latch = read_latch(paths)
    if latch is None or latch.name in ENDS:
        say("not armed: nothing to watch")
        return 0
    credentials = os.environ["CREDENTIALS_DIRECTORY"]
    Watcher(paths, latch.arming, credentials).run(read_hosts(credentials + "/sites"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
