"""A made-up server for the tests: a directory tree, and `systemctl`, `curl` and `journalctl` on PATH
that act on it. Nothing of the machine the tests run on is asked or changed."""
import json
import os
import sys
import tempfile
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import common  # noqa: E402

CONF = "# from the operator\n[Service]\nEnvironment=JKBASE_BACKUP_CONFIG=/etc/jkbase/backup.toml\n"
URL = "https://alarm.example/ping/5ecret-0123"

FAKE = '''#!%s -IS
import json, os, sys
root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
tool, args = os.path.basename(__file__), sys.argv[1:]
with open(root + "/calls", "a") as f:
    f.write(json.dumps([tool, *args, *sorted(os.environ.values())]) + "\\n")
with open(root + "/sys.json") as f:
    s = json.load(f)
def save():
    with open(root + "/sys.json", "w") as f:
        json.dump(s, f)
conf = root + "/etc/systemd/system/jkbase.service.d/95-backups.conf"
if tool == "systemctl":
    if s.get("dead"):
        sys.exit(1)
    if args[0] == "daemon-reload":
        if s.get("reload_fails", 0) > 0:
            s["reload_fails"] -= 1
            save()
            sys.exit(1)
        s["conf"] = os.path.exists(conf)
        save()
    elif args[:2] == ["restart", "jkbase.service"]:
        s["restarts"] += 1
        s["pid"] += 1
        s["props"].update(InvocationID="inv%%d" %% s["pid"], NRestarts="0", MainPID=str(s["pid"]))
        d = root + "/proc/%%d" %% s["pid"]
        os.makedirs(d)
        with open(d + "/environ", "w") as f:
            f.write("A=1\\0" + ("JKBASE_BACKUP_CONFIG=/x\\0" if s["conf"] or s.get("sticky") else ""))
        with open(d + "/cmdline", "w") as f:
            f.write("jkbase-server\\0")
        os.symlink(root + "/jkbase-server", d + "/exe")
        flag = root + "/var/jkbase/.upgrading"
        s["flag"] = open(flag).read() if os.path.exists(flag) else ""
        save()
    elif args[0] == "show":
        props = dict(s["props"], ExecStart="{ path=%%s/jkbase-server ; argv[]=x ; }" %% root + s.get("args", ""),
                     Environment="A=1 " + s.get("env", "") + (" JKBASE_BACKUP_CONFIG=/x" if s["conf"] else ""),
                     EnvironmentFiles=root + "/env (ignore_errors=no)", Job=s.get("job", ""),
                     FragmentPath=root + "/jkbase.service", DropInPaths=" ".join([root + "/service.d/all.conf"] + [conf] * s["conf"]))
        if args[1] == "jkbase-backup-off.path":
            props = {"ActiveState": s["path"]}
        for a in args[2:]:
            if a.startswith("--property="):
                k = a.split("=")[1]
                print(props[k] if "--value" in args else k + "=" + props[k])
elif tool == "curl":
    if "-K" in args:
        with open(root + "/pings", "a") as f:
            f.write(sys.stdin.read() + "--\\n")
        print("curl: could not reach https://alarm.example/ping/5ecret-0123", file=sys.stderr)
        sys.exit(s["ping"])
    if args[-1].endswith(":9090/health"):
        sys.exit(s["health"])
    code = s["sites"].get(args[-1].split("/")[2], "000")
    print(code, end="")
    sys.exit(28 if code == "000" else 0)
elif tool == "journalctl":
    with open(root + "/journal") as f:
        sys.stdout.write(f.read())
'''


class Case(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR", "/var/tmp"))
        self.addCleanup(self.tmp.cleanup)
        self.root = self.tmp.name
        self.paths = p = common.Paths(self.root)
        for d in (p.dropins, p.etc, p.watch, p.off, p.build_cgroup, self.root + "/run", self.root + "/bin",
                  p.data + "/builds", p.data + "/hosting", p.proc + "/100/task/77"):
            os.makedirs(d)
        for tool in ("systemctl", "curl", "journalctl"):
            self.put(f"{self.root}/bin/{tool}", FAKE % sys.executable, 0o755)
        self.put(p.backup_conf, CONF)
        self.put(self.root + "/jkbase-server", "the program")
        self.put(self.root + "/env", "A=1\n")
        self.put(self.root + "/jkbase.service", "[Service]\nExecStart=x\n")
        os.mkdir(self.root + "/service.d")
        self.put(self.root + "/service.d/all.conf", "# no JKBASE_BACKUP_CONFIG=/y here\n[Service]\n")
        self.put(self.root + "/journal", "")
        self.put(p.build_cgroup + "/cgroup.events", "populated 0\nfrozen 0\n")
        self.put(p.proc + "/100/environ", "A=1\0JKBASE_BACKUP_CONFIG=/x\0")
        self.put(p.proc + "/100/cmdline", "jkbase-server\0")
        self.put(p.proc + "/100/task/77/comm", "tokio-runtime-w\n")
        os.symlink(self.root + "/jkbase-server", p.proc + "/100/exe")
        self.set(pid=100, conf=True, restarts=0, path="active", health=0, ping=0, sites={},
                 props={"ActiveState": "active", "NRestarts": "0", "InvocationID": "inv100", "MainPID": "100"})
        self.latch("armed 1700000000 - -\n")
        path = os.environ["PATH"]
        os.environ["PATH"] = f"{self.root}/bin:{path}"
        self.addCleanup(os.environ.__setitem__, "PATH", path)
        self.said = []
        for m in ("watch", "off", "ctl"):
            if m in sys.modules:
                self.patch(sys.modules[m], "say", self.said.append)

    def put(self, path, text, mode=0o644):
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(path, mode)

    def patch(self, thing, name, value):
        old = getattr(thing, name)
        setattr(thing, name, value)
        self.addCleanup(setattr, thing, name, old)

    def sys(self):
        with open(self.root + "/sys.json", encoding="ascii") as f:
            return json.load(f)

    def set(self, **kw):
        s = self.sys() if os.path.exists(self.root + "/sys.json") else {}
        props = {**s.get("props", {}), **kw.pop("props", {})}
        self.put(self.root + "/sys.json", json.dumps({**s, **kw, "props": props}))

    def latch(self, text=None):
        if text is not None:
            self.put(self.paths.latch, text)
        with open(self.paths.latch, encoding="ascii") as f:
            return f.read()

    def calls(self):
        try:
            with open(self.root + "/calls", encoding="ascii") as f:
                return f.read()
        except FileNotFoundError:
            return ""

    def flag(self, age=0):
        self.put(self.paths.upgrading, f"{int(time.time()) - age}\n1234\n")
