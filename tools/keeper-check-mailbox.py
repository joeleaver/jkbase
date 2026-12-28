#!/usr/bin/env python3
"""Make the files of a mail VM's data disk, with some mail, calendar entries, contacts and files in them, for tools/keeper-check-onbox.sh.

  sudo tools/keeper-check-mailbox.py <stalwart> <config.json> <dir> [letters]
  sudo LOAD=1 tools/keeper-check-mailbox.py <stalwart> <config.json> <dir>    store letters until killed
  sudo COST=1 tools/keeper-check-mailbox.py <stalwart> <config.json> <dir>    what a check's server costs
  sudo PHOTOS=150 tools/keeper-check-mailbox.py <stalwart> <config.json> <dir> 3    also as many contacts and events of 100 KB,
                                                                                    and large notices of changes to a calendar

<dir> gets volumes/mailbox as the mail VM has it: the tree and the bodies' files, root's as there. The
program runs in <dir>'s own root (it is static), in a network namespace without a way out, and is
killed at the end, as by a power cut. LOAD goes on with the volumes/mailbox that is there. COST opens
it three times as the check does (export, console, server), below an overlay in memory, and prints what
each took, held at most and had written.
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
load, cost, photos = "LOAD" in os.environ, "COST" in os.environ, int(os.environ.get("PHOTOS", 0))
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


ENV = {
    "PATH": os.environ["PATH"],
    "STALWART_HOSTNAME": "mail.example.com",
    "STALWART_RECOVERY_MODE": "1",
    "STALWART_RECOVERY_MODE_OFFLINE": "1",
    "STALWART_RECOVERY_MODE_BIND": "127.0.0.1",
    "STALWART_RECOVERY_MODE_PORT": "8080",
    "STALWART_RECOVERY_MODE_LOG_LEVEL": "error",
    "STALWART_RECOVERY_ADMIN": "admin:{PLAIN}made-up",
}


def start():
    p = subprocess.Popen(["chroot", root, "/stalwart", "--config", "/config.json"], env=ENV, stdout=subprocess.DEVNULL)
    for _ in range(600):
        try:
            call("x:Domain/get", {})
            return p
        except OSError:
            assert p.poll() is None, "the mail server ended"
            time.sleep(0.1)
    raise SystemExit("the mail server didn't answer")


def ask(method, path, body=None, kind="application/json", auth=AUTH):
    c = http.client.HTTPConnection("127.0.0.1", 8080, timeout=60)
    c.request(method, path, body, {"Authorization": auth, "Content-Type": kind})
    r = c.getresponse()
    said = r.read()
    return r.status, said


def answer_to(method, arguments):
    using = ["urn:ietf:params:jmap:core", "urn:ietf:params:jmap:mail", "urn:stalwart:jmap",
             "urn:ietf:params:jmap:calendars", "urn:ietf:params:jmap:contacts", "urn:ietf:params:jmap:filenode",
             "urn:ietf:params:jmap:sieve", "urn:ietf:params:jmap:vacationresponse"]
    status, said = ask("POST", "/jmap/", json.dumps({"using": using, "methodCalls": [[method, arguments, "0"]]}))
    assert status == 200, (method, status, said[:300])
    return json.loads(said)["methodResponses"][0]


def call(method, arguments):
    name, answer, _ = answer_to(method, arguments)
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


def store_others(account, name, n):
    calendar, book = (call(f"{kind}/get", {"accountId": account})["list"][0]["id"] for kind in ("Calendar", "AddressBook"))
    for i in range(n):
        words = random.Random(f"{name} {i}").randbytes(700).hex()
        status, said = ask("POST", f"/jmap/upload/{account}/", f"file {i} of {name}: {words}".encode(), "text/plain")
        assert status == 200, (status, said)
        for kind, value in (
            ("CalendarEvent", {"@type": "Event", "uid": f"{name}-{i}", "title": f"meeting {i}", "description": words,
                               "start": "2026-12-01T10:00:00", "timeZone": "Europe/Berlin", "duration": "PT1H",
                               "calendarIds": {calendar: True}}),
            ("ContactCard", {"@type": "Card", "version": "1.0", "uid": f"{name}-{i}", "name": {"full": f"Person {i}"},
                             "notes": {"a": {"note": words}}, "addressBookIds": {book: True}}),
            ("FileNode", {"@type": "File", "name": f"{i}.txt", "blobId": json.loads(said)["blobId"], "parentId": None}),
        ):
            call(f"{kind}/set", {"accountId": account, "create": {"n": value}})
    nothing = upload(account, b"", "text/plain")
    call("FileNode/set", {"accountId": account, "create": {"n": {
        "@type": "File", "name": "nothing.txt", "blobId": nothing, "parentId": None}}})
    call("FileNode/set", {"accountId": account, "create": {"n": {"@type": "Directory", "name": "empty", "parentId": None}}})


def upload(account, bytes_, kind):
    status, said = ask("POST", f"/jmap/upload/{account}/", bytes_, kind)
    assert status == 200, (status, said)
    return json.loads(said)["blobId"]


def store_rules(account, name):
    script = upload(account, f'require ["fileinto"];\nif header :contains "subject" "{name}" {{ fileinto "INBOX"; }}\n'.encode(),
                    "application/sieve")
    call("SieveScript/set", {"accountId": account, "create": {"n": {"name": "sorted", "blobId": script}}})
    call("VacationResponse/set", {"accountId": account, "update": {"singleton": {
        "isEnabled": True, "subject": "away", "textBody": f"{name} is away"}}})
    call("Identity/set", {"accountId": account, "create": {"n": {"name": "Second", "email": f"{name}@example.com"}}})


def store_large(account, n):
    calendar, book = (call(f"{kind}/get", {"accountId": account})["list"][0]["id"] for kind in ("Calendar", "AddressBook"))
    for i in range(n):
        photo = base64.b64encode(random.Random(f"photo {i}").randbytes(75_000)).decode()
        call("ContactCard/set", {"accountId": account, "create": {"n": {
            "@type": "Card", "version": "1.0", "uid": f"photo-{i}", "name": {"full": f"Pictured {i}"},
            "media": {"a": {"@type": "Media", "kind": "photo", "mediaType": "image/jpeg", "uri": f"data:image/jpeg;base64,{photo}"}},
            "addressBookIds": {book: True}}}})
        call("CalendarEvent/set", {"accountId": account, "create": {"n": {
            "@type": "Event", "uid": f"large-{i}", "title": f"long meeting {i}", "description": photo,
            "start": "2026-12-01T10:00:00", "timeZone": "Europe/Berlin", "duration": "PT1H", "calendarIds": {calendar: True}}}})
    # Else they prove nothing.
    for kind, asked in (("ContactCard", "name"), ("CalendarEvent", "title")):
        ids = all_ids(f"{kind}/query", {"accountId": account})
        name, said, _ = answer_to(f"{kind}/get", {"accountId": account, "ids": ids, "properties": [asked]})
        assert name == "error" and said["type"] == "serverUnavailable", f"the server gives {len(ids)} large ones of {kind} at once"


def store_notices(name, account, reader, n):
    """Each has the whole of the event it is about. The server makes one if anybody else may read the calendar."""
    calendar = call("Calendar/get", {"accountId": account})["list"][0]["id"]
    call("Calendar/set", {"accountId": account, "update": {calendar: {"shareWith": {reader: {"mayReadItems": True}}}}})
    auth = "Basic " + base64.b64encode(f"{name}@example.com%admin:made-up".encode()).decode()
    for i in range(n):
        words = random.Random(f"notice {i}").randbytes(220_000).hex()
        lines = "\r\n ".join(words[at:at + 70] for at in range(0, len(words), 70))
        event = (f"BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//made up//EN\r\nBEGIN:VEVENT\r\nUID:noticed-{i}\r\n"
                 f"DTSTAMP:20261201T100000Z\r\nDTSTART:20261201T100000Z\r\nSUMMARY:noticed {i}\r\n"
                 f"DESCRIPTION:\r\n {lines}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")
        status, said = ask("PUT", f"/dav/cal/{name}%40example.com/default/noticed-{i}.ics", event.encode(), "text/calendar", auth)
        assert status == 201, (status, said[:300])
    # Else they prove nothing.
    ids = all_ids("CalendarEventNotification/query", {"accountId": account})
    assert len(ids) == n, f"{len(ids)} notices of {n}"
    said = call("CalendarEventNotification/get", {"accountId": account, "ids": ids, "properties": ["event"]})
    assert len(json.dumps(said)) > 64 << 20, "the notices are less than the check reads of one answer"


def written():
    used = subprocess.run(["du", "-sm", os.path.join(over, "upper")], capture_output=True, text=True, check=True)
    return int(used.stdout.split()[0])


def command(what, *arguments, script=None, **more):
    """As the check's mail_store.rs runs it."""
    began = time.time()
    p = subprocess.Popen(["chroot", root, "/stalwart", "--config", "/config.json", *arguments], env=ENV | more,
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE if script else subprocess.DEVNULL)
    if script:
        p.stdin.write(script)
    p.stdin.close()
    printed = 0
    while script and (some := p.stdout.read(1 << 20)):
        printed += len(some)
    _, status, used = os.wait4(p.pid, 0)
    assert status == 0, (what, status)
    print(f"the {what}: {time.time() - began:.1f} s, {used.ru_maxrss >> 10} MiB held, {printed >> 20} MiB printed, "
          f"{written()} MiB written so far")


def all_ids(method, arguments):
    ids = []
    while more := call(method, arguments | {"position": len(ids), "limit": 5000})["ids"]:
        ids += more
    return ids


if cost:
    export = os.path.join(root, "tmp/export")
    os.makedirs(export)
    os.mknod(os.path.join(root, "null"), 0o20666, os.makedev(1, 3))
    for part in "abcdefghijklmnopqrstuvwxyz":
        os.symlink("/null", os.path.join(export, f"subspace_{part}"))
    command("export", "--export", "/tmp/export", EXPORT_TYPES="data,registry,changelog,queue,report,telemetry,tasks")
    command("console", "--console", script="".join(
        [f"scan {part}\\x00 {part}{chr(92)}xff\n" for part in "kmtyz"] + ["exit\n"]).encode())
if letters and not (load or cost):
    # So small a buffer that the first letters make tables.
    with open(config) as f, open(os.path.join(root, "config.json"), "w") as small:
        json.dump(json.load(f) | {"bufferSize": 8192}, small)
p = start()
if cost:
    began, wrote = time.time(), 0
    for account in all_ids("x:Account/query", {}):
        for kind, asked in (("Email", "blobId"), ("CalendarEvent", "title"), ("ContactCard", "name"), ("FileNode", "blobId"),
                            ("CalendarEventNotification", "comment")):
            ids = all_ids(f"{kind}/query", {"accountId": account})
            for at in range(0, len(ids), 500):
                call(f"{kind}/get", {"accountId": account, "ids": ids[at:at + 500], "properties": [asked]})
        wrote = max(wrote, written())
    with open(f"/proc/{p.pid}/status") as f:
        held = next(l for l in f if l.startswith("VmHWM")).split()[1]
    print(f"the server: {wrote} MiB written, {int(held) >> 10} MiB held, {time.time() - began:.1f} s to list")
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
NOTICES = 160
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
    store_others(box[0], name, max(3, letters // 20))
    store_rules(box[0], name)
    if photos and name == "ann":
        store_large(box[0], photos)
        store_notices(name, box[0], boxes["ben"][0], NOTICES)
p.kill()
p.wait()
os.rename(os.path.join(root, "data"), data)
shutil.rmtree(root)
