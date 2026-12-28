#!/usr/bin/env python3
"""Make the files of a mail VM's data disk, with some mail in them, for tools/keeper-check-onbox.sh.

  sudo tools/keeper-check-mailbox.py <stalwart> <config.json> <dir> [letters]

<dir> gets volumes/mailbox as the mail VM has it: the tree and the bodies' files, root's as there. The
program runs in <dir>'s own root (it is static), in a network namespace without a way out, and is
killed at the end, as by a power cut.
"""
import base64, http.client, json, os, random, shutil, signal, subprocess, sys, time

if os.environ.get("MAILBOX_INSIDE") is None:
    os.environ["MAILBOX_INSIDE"] = "1"
    os.execvp("unshare", ["unshare", "--net", "--pid", "--fork", "--kill-child", sys.executable, *sys.argv])

program, config, out = sys.argv[1:4]
letters = int(sys.argv[4]) if len(sys.argv) > 4 else 60
subprocess.run(["ip", "link", "set", "lo", "up"], check=True)
root = os.path.join(out, "root")
data = os.path.join(out, "volumes/mailbox")
os.makedirs(os.path.join(root, "data"))
os.makedirs(os.path.dirname(data))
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


p = start()
call("x:BlobStore/set", {"update": {"singleton": {"@type": "FileSystem", "path": "/data/blobs", "depth": 2}}})
p.send_signal(signal.SIGTERM)
assert p.wait(60) == 0
p = start()
manual = {"@type": "Manual"}
domain = made("x:Domain", {"name": "example.com", "dkimManagement": manual, "dnsManagement": manual,
                           "certificateManagement": manual})
rng = random.Random(7)
for name in ("ann", "ben"):
    account = made("x:Account", {"@type": "User", "name": name, "domainId": domain})
    boxes = call("Mailbox/get", {"accountId": account})["list"]
    inbox = next(b["id"] for b in boxes if b["role"] == "inbox")
    for i in range(letters):
        size = 400_000 if i % 20 == 0 else rng.randrange(200, 9000)
        body = base64.encodebytes(rng.randbytes(size)).replace(b"\n", b"\r\n")
        text = (f"From: <{name}@example.com>\r\nTo: <{name}@example.com>\r\nSubject: letter {i}\r\n"
                f"Message-ID: <{name}-{i}@example.com>\r\n\r\n").encode() + body
        status, said = ask("POST", f"/jmap/upload/{account}/", text, "message/rfc822")
        assert status == 200, (status, said)
        call("Email/import", {"accountId": account, "emails": {
            "e": {"blobId": json.loads(said)["blobId"], "mailboxIds": {inbox: True}}}})
p.kill()
p.wait()
os.rename(os.path.join(root, "data"), data)
shutil.rmtree(root)
