#!/usr/bin/env python3
"""Make the files of a mail VM's data disk, with some mail in them, for tools/keeper-check-onbox.sh.

  sudo tools/keeper-check-mailbox.py <stalwart> <config.json> <dir> [letters]
  sudo LOAD=1 tools/keeper-check-mailbox.py <stalwart> <config.json> <dir>    store letters until killed
  sudo COST=1 tools/keeper-check-mailbox.py <stalwart> <config.json> <dir>    what a check's server costs

<dir> gets volumes/mailbox as the mail VM has it: the tree and the bodies' files, root's as there. The
program runs in <dir>'s own root (it is static), in a network namespace without a way out, and is
killed at the end, as by a power cut. LOAD goes on with the volumes/mailbox that is there. COST opens
it as the check does, below an overlay in memory, and prints what the server wrote and held at most.
"""
import base64, http.client, json, os, random, shutil, signal, subprocess, sys, time
from concurrent.futures import ThreadPoolExecutor

if os.environ.get("MAILBOX_INSIDE") is None:
    os.environ["MAILBOX_INSIDE"] = "1"
    os.execvp("unshare", ["unshare", "--net", "--mount", "--pid", "--fork", "--kill-child", "--mount-proc", sys.executable, *sys.argv])

program, config, out = sys.argv[1:4]
letters = int(sys.argv[4]) if len(sys.argv) > 4 else 60
subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
root = os.path.join(out, "root")
data = os.path.join(out, "volumes/mailbox")
load, cost = "LOAD" in os.environ, "COST" in os.environ
os.makedirs(os.path.join(root, "data"))
os.makedirs(os.path.dirname(data), exist_ok=True)
if load:
    subprocess.run(["mount", "--bind", data, os.path.join(root, "data")], check=True)
if cost:
    over = os.path.join(out, "over")
    os.makedirs(over)
    subprocess.run(["mount", "-t", "tmpfs", "none", over], check=True)
    os.makedirs(os.path.join(over, "upper"))
    os.makedirs(os.path.join(over, "work"))
    subprocess.run(["mount", "-t", "overlay", "overlay", os.path.join(root, "data"), "-o",
                    f"lowerdir={data},upperdir={over}/upper,workdir={over}/work"], check=True)
shutil.copy(program, os.path.join(root, "stalwart"))
shutil.copy(config, os.path.join(root, "config.json"))
# It won't start without certificates to trust, though it has nobody to call.
os.makedirs(os.path.join(root, "etc/ssl/certs"))
shutil.copy("/etc/ssl/certs/ca-certificates.crt", os.path.join(root, "etc/ssl/certs"))
AUTH = "Basic " + base64.b64encode(b"admin:made-up").decode()


def start():
    env = {
        "STALWART_HOSTNAME": "mail.example.com",
        "STALWART_RECOVERY_MODE": "1",
        "STALWART_RECOVERY_MODE_OFFLINE": "1",
        "STALWART_RECOVERY_MODE_BIND": "127.0.0.1",
        "STALWART_RECOVERY_MODE_PORT": "8080",
        "STALWART_RECOVERY_MODE_LOG_LEVEL": "error",
        "STALWART_RECOVERY_ADMIN": "admin:{PLAIN}made-up",
    }
    p = subprocess.Popen(["chroot", root, "/stalwart", "--config", "/config.json"], env=env | {"PATH": os.environ["PATH"]},
                         stdout=subprocess.DEVNULL)
    for _ in range(600):
        try:
            call("x:Domain/get", {})
            return p
        except OSError:
            assert p.poll() is None, "the mail server ended"
            time.sleep(0.1)
    raise SystemExit("the mail server didn't answer")


def ask(method, path, body=None, kind="application/json"):
    c = http.client.HTTPConnection("127.0.0.1", 8080, timeout=60)
    c.request(method, path, body, {"Authorization": AUTH, "Content-Type": kind})
    r = c.getresponse()
    said = r.read()
    return r.status, said


def call(method, arguments):
    using = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:stalwart:jmap"]
    status, said = ask("POST", "/jmap/", json.dumps({"using": using, "methodCalls": [[method, arguments, "0"]]}))
    assert status == 200, (method, status, said[:300])
    name, answer, _ = json.loads(said)["methodResponses"][0]
    refused = [answer.get(k) for k in ("notCreated", "notUpdated") if answer.get(k)]
    assert name == method and not refused, (method, answer)
    return answer


def made(kind, value):
    return call(f"{kind}/set", {"create": {"n": value}})["created"]["n"]["id"]


def inbox_of(account):
    boxes = call("Mailbox/get", {"accountId": account})["list"]
    return next(b["id"] for b in boxes if b["role"] == "inbox")


def store(account, inbox, name, i):
    rng = random.Random(f"{name} {i}")
    size = 400_000 if i % 20 == 0 and letters < 5000 else rng.randrange(200, 9000)
    body = base64.encodebytes(rng.randbytes(size)).replace(b"\n", b"\r\n")
    # What the check takes for a sign of damage, or for its answer, in the letters' own words.
    subject = "SST corrupted: WAL corrupted" if i == 1 else f"letter {i}"
    text = (f"From: <{name}@example.com>\r\nTo: <{name}@example.com>\r\nSubject: {subject}\r\n"
            f"Message-ID: <{name}-{i}@example.com>\r\n\r\n").encode() + body
    status, said = ask("POST", f"/jmap/upload/{account}/", text, "message/rfc822")
    assert status == 200, (status, said)
    call("Email/import", {"accountId": account, "emails": {
        "e": {"blobId": json.loads(said)["blobId"], "mailboxIds": {inbox: True}}}})


def all_ids(method, arguments):
    ids = []
    while more := call(method, arguments | {"position": len(ids), "limit": 5000})["ids"]:
        ids += more
    return ids


if letters and not (load or cost):
    # So small a buffer that the first letters make tables.
    with open(config) as f, open(os.path.join(root, "config.json"), "w") as small:
        json.dump(json.load(f) | {"bufferSize": 8192}, small)
p = start()
if cost:
    began, wrote = time.time(), 0
    for account in all_ids("x:Account/query", {}):
        ids = all_ids("Email/query", {"accountId": account})
        for at in range(0, len(ids), 500):
            call("Email/get", {"accountId": account, "ids": ids[at:at + 500], "properties": ["blobId"]})
        used = subprocess.run(["du", "-sm", os.path.join(over, "upper")], capture_output=True, text=True, check=True)
        wrote = max(wrote, int(used.stdout.split()[0]))
    with open(f"/proc/{p.pid}/status") as f:
        held = next(l for l in f if l.startswith("VmHWM")).split()[1]
    print(f"the server alone: {wrote} MiB written, {int(held) >> 10} MiB held, {time.time() - began:.1f} s to list")
    p.kill()
    sys.exit()
if load:
    accounts = {a["name"]: a["id"] for a in call("x:Account/get", {"ids": None})["list"]}
    with ThreadPoolExecutor(6) as pool:
        def on(worker):
            name = ("ann", "ben")[worker % 2]
            inbox = inbox_of(accounts[name])
            for i in range(10**6 * (worker + 1), 10**6 * (worker + 2)):
                store(accounts[name], inbox, name, i)
        for done in [pool.submit(on, w) for w in range(6)]:
            done.result()
call("x:BlobStore/set", {"update": {"singleton": {"@type": "FileSystem", "path": "/data/blobs", "depth": 2}}})


def restart():
    p.send_signal(signal.SIGTERM)
    assert p.wait(60) == 0
    return start()


p = restart()
manual = {"@type": "Manual"}
FEW = 10
boxes = {}
if letters:
    domain = made("x:Domain", {"name": "example.com", "dkimManagement": manual, "dnsManagement": manual,
                               "certificateManagement": manual})
    for name in ("ann", "ben"):
        account = made("x:Account", {"@type": "User", "name": name, "domainId": domain})
        boxes[name] = account, inbox_of(account)
        for i in range(FEW):
            store(*boxes[name], name, i)
    # What is stored from here on stays in the log, unless it is a large mailbox.
    assert any(f.endswith(".sst") for f in os.listdir(os.path.join(root, "data/db/sst"))), "no table"
    shutil.copy(config, os.path.join(root, "config.json"))
    p = restart()
for name, box in boxes.items():
    with ThreadPoolExecutor(8) as pool:
        list(pool.map(lambda i: store(*box, name, i), range(FEW, letters)))
p.kill()
p.wait()
os.rename(os.path.join(root, "data"), data)
shutil.rmtree(root)
