#!/usr/bin/env python3
"""The CDN's zone pool at Bunny, by the operator, off the server (docs/cdn-operations.md).

  cdn-zones.py make  --count N --origin-host HOST   create empty zones
  cdn-zones.py key   --out FILE                     make the server's key, for the recorded zones
  cdn-zones.py forget --zone ID                     take a zone deleted at Bunny off the record
  cdn-zones.py check                                pool low? key running out? balance low?

It needs the account's own key, which can do everything to every project of the account, so:

- It runs on the operator's machine. The key is read from a private file and never printed, nor is
  the one it makes, nor any answer of the provider's.
- **It changes nothing without --apply.** Without, it prints what it would send.
- **It changes no zone.** It creates zones, each with its monthly cap in the same call, and what it
  created is in the record file. No other zone's id is ever sent but to see that the new key can't
  read it.
- The server's key names its zones one by one. An empty list is refused: by Bunny's guide it would
  mean every zone of the account.

The record file (--record) is the operator's: keep it. It holds no secret.
"""

import argparse
import datetime as dt
import http.client
import json
import os
import re
import secrets
import stat
import sys
import urllib.error
import urllib.parse
import urllib.request

API = "https://api.bunny.net"
PERMISSIONS = ["PullZone.Read", "PullZone.Update", "PullZone.Purge", "PullZone.Statistics"]
RECORD = os.path.expanduser("~/.config/jkbase/cdn-zones.json")
MOST_AT_ONCE = 50
UNITS = {"TB": 10**12, "GB": 10**9, "MB": 10**6}


class Stop(Exception):
    """Said to the operator, and the end. Never holds a key or an answer's text."""


class Unsure(Stop):
    """No answer came: the call may have been done or not."""


def size(text):
    m = re.fullmatch(r"(\d{1,6}) ?(TB|GB|MB)", text.strip().upper())
    n = int(m[1]) * UNITS[m[2]] if m else 0
    if n == 0:
        # 0 is "no limit" at Bunny.
        raise argparse.ArgumentTypeError("write it like 1GB, and not 0: that would be no limit")
    return n


def read_private(path):
    """The one line in a file only its owner can read, not through a link."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as e:
        raise Stop(f"can't open {path}: {e.strerror}") from None
    with os.fdopen(fd) as f:
        st = os.fstat(f.fileno())
        if not stat.S_ISREG(st.st_mode) or st.st_uid not in (0, os.geteuid()):
            raise Stop(f"{path} must be a plain file of your own")
        if st.st_mode & 0o077:
            raise Stop(f"{path} can be read by others: chmod 600 it")
        value = f.read(4096).strip()
    if not re.fullmatch(r"[\x21-\x7e]{16,}", value):
        raise Stop(f"{path} doesn't hold one key and nothing else")
    return value


class NoRedirect(urllib.request.HTTPRedirectHandler):
    """A redirect would take the key along."""

    def redirect_request(self, *_):
        return None


class Api:
    def __init__(self, key, base=API):
        self.key, self.base = key, base
        self.open = urllib.request.build_opener(
            NoRedirect, urllib.request.ProxyHandler({})
        ).open

    def call(self, method, path, body=None):
        """(status, answer). Never repeated here: a second create is a second zone."""
        data = None if body is None else json.dumps(body).encode()
        headers = {"AccessKey": self.key, "Accept": "application/json"}
        if data is not None:
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(self.base + path, data, headers, method=method)
        try:
            with self.open(req, timeout=30) as r:
                status, raw = r.status, r.read()
        except urllib.error.HTTPError as e:
            status, raw = e.code, e.read()
        except (OSError, http.client.HTTPException) as e:
            raise Unsure(f"{method} {bare(path)}: no answer ({type(e).__name__})") from None
        try:
            return status, json.loads(raw) if raw.strip() else None
        except ValueError:
            return status, None

    def ok(self, method, path, body=None):
        status, answer = self.call(method, path, body)
        if not 200 <= status < 300:
            name = answer.get("ErrorKey") if isinstance(answer, dict) else None
            name = name if isinstance(name, str) and re.fullmatch(r"[\w.\-]{1,60}", name) else ""
            raise Stop(f"{method} {bare(path)}: HTTP {status} {name}".rstrip())
        return answer


def bare(path):
    return path.split("?")[0]


def items(answer):
    """A list answer, paged or not."""
    if isinstance(answer, dict):
        return answer.get("Items") or [], bool(answer.get("HasMoreItems"))
    return answer or [], False


def all_zones(api, search=""):
    page, out = 1, []
    while True:
        q = urllib.parse.urlencode({"page": page, "perPage": 1000, "search": search})
        got, more = items(api.ok("GET", f"/pullzone?{q}"))
        out += got
        if not more:
            return out
        page += 1


# --- the record -----------------------------------------------------------------------------------


def load(path):
    try:
        with open(path) as f:
            rec = json.load(f)
    except FileNotFoundError:
        return {"zones": [], "key": None}
    except ValueError:
        raise Stop(f"{path} is damaged; it is the only list of our zones, so repair it") from None
    return rec


def save(path, rec):
    """Whole or not at all: it is what says which zones are ours."""
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    tmp = f"{path}.{os.getpid()}.tmp"
    with open(tmp, "w") as f:
        json.dump(rec, f, indent=1)
        f.flush()
        os.fsync(f.fileno())
    os.replace(tmp, path)


def ids(rec):
    out = [z["id"] for z in rec["zones"] if z.get("id")]
    if not all(type(i) is int and i > 0 for i in out) or len(set(out)) != len(out):
        raise Stop("the record holds an id that is none, or one twice")
    return out


# --- make -----------------------------------------------------------------------------------------


def empty(zone, name, cap):
    """What is wrong with a zone just made, or None."""
    if zone.get("Name") != name:
        return "it has another name"
    if zone.get("MonthlyBandwidthLimit") != cap:
        return "its monthly cap isn't the one asked for"
    if own_hosts(zone) or zone.get("EdgeRules"):
        return "it isn't empty"
    return None


def own_hosts(zone):
    return [h for h in zone.get("Hostnames") or [] if not h.get("IsSystemHostname")]


def make(args, api):
    rec = load(args.record)
    if not 1 <= args.count <= MOST_AT_ONCE:
        raise Stop(f"--count is 1 to {MOST_AT_ONCE}")
    if not re.fullmatch(r"(?=.{4,253}$)([a-z0-9]([a-z0-9-]*[a-z0-9])?\.)+[a-z][a-z0-9-]*", args.origin_host):
        raise Stop("--origin-host must be a hostname")

    def body(name, cap):
        return {
            "Name": name,
            "OriginUrl": f"https://{args.origin_host}",
            "VerifyOriginSSL": True,
            "Type": 0,
            # In the create call: a zone never exists without one.
            "MonthlyBandwidthLimit": cap,
        }

    if not args.apply:
        shown = json.dumps(body("<32 random characters>", args.cap))
        print(f"dry run: would create {args.count} zones, each with\n  POST /pullzone {shown}")
        print("add --apply to do it")
        return 0
    # Those an earlier run lost the answer for come first.
    todo = [z for z in rec["zones"] if not z.get("id")]
    for z in todo:
        print("finishing a zone an earlier run began")
        finish(args, api, rec, z, body, look=True)
    for _ in range(args.count):
        # A name says nothing about jkbase or a project: it shows in public DNS.
        z = {"name": "z" + secrets.token_hex(15), "cap": args.cap, "id": None}
        rec["zones"].append(z)
        # On record before it exists, so a zone can't be left behind unknown.
        save(args.record, rec)
        finish(args, api, rec, z, body, look=False)
    print(f"the pool's record has {len(ids(rec))} zones: {args.record}")
    print("next: make a new server key (key --out …), install it, then enter the zones")
    return 0


def finish(args, api, rec, z, body, look):
    """Create the recorded zone `z`, or find it if it was created already."""
    found = lookup(api, z["name"]) if look else None
    if found is None:
        try:
            answer = api.ok("POST", "/pullzone", body(z["name"], z["cap"]))
            found = answer.get("Id") if isinstance(answer, dict) else None
        except Unsure:
            print("no answer; looking whether it was created")
        if type(found) is not int or found <= 0:
            found = lookup(api, z["name"])
        if found is None:
            raise Stop("a zone wasn't created; run it again, it goes on from here")
    wrong = empty(api.ok("GET", f"/pullzone/{found}") or {}, z["name"], z["cap"])
    if wrong:
        # Left as it is, and out of the record's usable ones: a person has to look.
        raise Stop(f"zone {found} was created, but {wrong}. Delete it in Bunny's dashboard, and its "
                   f"entry without an id from {args.record}")
    z["id"] = found
    save(args.record, rec)
    print(f"zone {found}: created, cap {z['cap']} bytes a month, read back")


def lookup(api, name):
    """The id of the zone of exactly this random name, which only this script can have made."""
    if not re.fullmatch(r"z[0-9a-f]{30}", name):
        raise Stop("the record holds a name this script didn't make")
    hits = [z for z in all_zones(api, name) if z.get("Name") == name]
    return hits[0]["Id"] if len(hits) == 1 else None


# --- key ------------------------------------------------------------------------------------------


def make_key(args, api, base):
    rec = load(args.record)
    zones = ids(rec)
    if not zones:
        raise Stop("no zones on record. A key for none is refused: it may open every zone there is")
    if not 1 <= args.days <= 400:
        raise Stop("--days is 1 to 400")
    if os.path.lexists(args.out):
        raise Stop(f"{args.out} exists; give a new file name, the server's old key still works")
    end = dt.datetime.now(dt.timezone.utc).replace(microsecond=0) + dt.timedelta(days=args.days)
    want = {
        "Name": f"cdn-pool-{end:%Y%m%d}-{secrets.token_hex(4)}",
        "Expiry": end.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "Permissions": PERMISSIONS,
        "Resources": {"pullzone": [str(i) for i in zones]},
        "GlobalAllow": False,
    }
    if args.server_ip:
        want["ValidIps"] = args.server_ip
    if not args.apply:
        print(f"dry run: would create a key with\n  POST /apikey/scoped {json.dumps(want)}")
        print(f"and write it to {args.out}; add --apply to do it")
        return 0
    for z in zones:
        if api.call("GET", f"/pullzone/{z}")[0] == 404:
            raise Stop(f"Bunny has no zone {z} any more. If you deleted it, run: forget --zone {z}")
    others = [z["Id"] for z in all_zones(api) if z["Id"] not in zones]
    if not others:
        raise Stop("the account has no zone outside the pool, so it can't be shown that the key "
                   "stops there. Create an empty one by hand, and delete it afterwards")
    # Before the key exists, so that it can't be lost for want of a place.
    fd = os.open(args.out, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    key_id = None
    try:
        with os.fdopen(fd, "w") as f:
            made = api.ok("POST", "/apikey/scoped", want) or {}
            key_id, key = made.get("Id"), made.get("Key")
            if not key_id or not isinstance(key, str) or not re.fullmatch(r"[\x21-\x7e]{16,}", key):
                raise Stop("the answer to the key's creation makes no sense")
            f.write(key + "\n")
            f.flush()
            os.fsync(f.fileno())
        test_key(api, Api(key, base), key_id, want, zones, others, bool(args.server_ip))
    except BaseException:
        # Also when interrupted: a key that isn't shown to be narrow must not live.
        os.unlink(args.out)
        drop_key(api, key_id, want["Name"])
        raise
    rec["key"] = {"id": key_id, "expiry": want["Expiry"], "zones": zones}
    save(args.record, rec)
    print(f"key {key_id} for {len(zones)} zones, until {want['Expiry']}, is in {args.out}")
    print("move it to the server, delete it here, and delete the old key at Bunny once the server "
          "runs with the new one")
    return 0


def drop_key(api, key_id, name):
    try:
        if key_id is None:
            got, _ = items(api.ok("GET", "/apikey/scoped?page=1&perPage=1000"))
            key_id = next((k["Id"] for k in got if k.get("Name") == name), None)
        if key_id is not None:
            api.ok("DELETE", f"/apikey/scoped/{urllib.parse.quote(key_id, safe='')}")
            print("the new key was deleted again", file=sys.stderr)
    except Stop:
        print(f"DELETE THE KEY NAMED {name} in Bunny's dashboard: it may exist", file=sys.stderr)


def test_key(api, new, key_id, want, zones, others, ip_bound):
    """The key is what was asked for, by what the provider says and by what it does."""
    got = key_of(api, key_id)
    if got.get("GlobalAllow") is not False:
        raise Stop("the new key isn't limited")
    if sorted(got.get("Permissions") or []) != sorted(p.lower() for p in PERMISSIONS):
        raise Stop("the new key has other permissions than asked for")
    if not until(got.get("Expiry")):
        raise Stop("the new key never expires")
    has = {k: sorted(str(r.get("Id")) for r in v or []) for k, v in (got.get("Resources") or {}).items()}
    if {k: v for k, v in has.items() if v} != {"pullzone": sorted(want["Resources"]["pullzone"])}:
        raise Stop("the new key is for other zones than asked for")
    if ip_bound:
        print("the key works from the server's address only, so what it opens isn't tried here: do "
              "it there (docs/cdn-operations.md)")
        return
    for z in zones:
        if new.call("GET", f"/pullzone/{z}")[0] != 200:
            raise Stop(f"the new key can't read zone {z}")
    # Reads alone: should the key be wider than it should, nothing happens to them.
    for z in others:
        refused(new, f"/pullzone/{z}", "a zone outside the pool")
    for path in ("/statistics", "/billing", "/apikey/scoped"):
        refused(new, path, path)
    print(f"the key opens its {len(zones)} zones and none of the account's {len(others)} others")


def refused(new, path, what):
    status, _ = new.call("GET", path)
    if status not in (401, 403):
        raise Stop(f"the new key must not open {what}, and the answer was HTTP {status}")


def key_of(api, key_id):
    return api.ok("GET", f"/apikey/scoped/{urllib.parse.quote(key_id, safe='')}") or {}


def until(text):
    m = re.match(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d", text or "")
    return dt.datetime.fromisoformat(m[0]).replace(tzinfo=dt.timezone.utc) if m else None


# --- forget ---------------------------------------------------------------------------------------


def forget(args, api):
    """Take zones off the record that Bunny says are gone. Only those: a zone that exists and isn't
    on record is one nobody knows to be ours."""
    rec = load(args.record)
    gone = set(args.zone)
    unknown = gone - set(ids(rec))
    if unknown:
        raise Stop(f"not on record: {', '.join(map(str, sorted(unknown)))}")
    if not same_account(api, rec, gone):
        raise Stop("no other zone on record and no server key is in this account: is it the right "
                   "one? In another, every zone looks deleted")
    names = {z["id"]: z["name"] for z in rec["zones"] if z.get("id")}
    for i in sorted(gone):
        status, _ = api.call("GET", f"/pullzone/{i}")
        # Asked twice, in two ways: this can't be undone by asking again.
        if status != 404 or lookup(api, names[i]) is not None:
            raise Stop(f"zone {i} isn't gone (HTTP {status}); nothing was forgotten. Delete it in "
                       "Bunny's dashboard first, and only if `jkbase cdn zones` says parked")
    if not args.apply:
        print(f"dry run: would forget {len(gone)} zones; add --apply to do it")
        return 0
    rec["gone"] = rec.get("gone", []) + [z for z in rec["zones"] if z.get("id") in gone]
    rec["zones"] = [z for z in rec["zones"] if z.get("id") not in gone]
    save(args.record, rec)
    print(f"forgotten: {', '.join(map(str, sorted(gone)))}. {len(ids(rec))} zones are left on record")
    return 0


def same_account(api, rec, but):
    """Something else on record is in the account the key is for."""
    key = rec.get("key")
    if key:
        status, found = api.call("GET", f"/apikey/scoped/{urllib.parse.quote(key['id'], safe='')}")
        if status == 200 and isinstance(found, dict):
            return True
    return any(api.call("GET", f"/pullzone/{i}")[0] == 200 for i in ids(rec) if i not in but)


# --- check ----------------------------------------------------------------------------------------


def check(args, api):
    rec, bad = load(args.record), []
    zones = ids(rec)
    free = 0
    for i in zones:
        status, z = api.call("GET", f"/pullzone/{i}")
        if status == 404:
            continue  # parked, and deleted by the operator
        if status != 200 or not isinstance(z, dict):
            bad.append(f"zone {i} can't be read (HTTP {status})")
            continue
        if not z.get("MonthlyBandwidthLimit"):
            bad.append(f"zone {i} has NO monthly limit")
        # What the server has touched, it has given rules.
        free += not own_hosts(z) and not z.get("EdgeRules")
    print(f"pool: {free} free of {len(zones)} made")
    if free < args.free_min:
        bad.append(f"only {free} zones are free: make more")
    if any(not z.get("id") for z in rec["zones"]):
        bad.append("a zone was begun and not finished: run make again")
    key = rec.get("key")
    if key is None:
        bad.append("no server key on record")
    else:
        end = until(key_of(api, key["id"]).get("Expiry"))
        left = (end - dt.datetime.now(dt.timezone.utc)).days if end else None
        print(f"server key: {'no expiry' if left is None else f'{left} days left'}")
        if left is None:
            bad.append("the server key never expires")
        elif left < args.key_days_min:
            bad.append(f"the server key runs out in {left} days: make a new one")
        # It may name some that are forgotten since: they open nothing.
        if set(zones) - set(key["zones"]):
            bad.append("zones were made after the server key: make a new one")
    bill = api.ok("GET", "/billing") or {}
    balance = bill.get("Balance")
    if not isinstance(balance, (int, float)):
        bad.append("the balance can't be read")
    else:
        print(f"balance: ${balance:.2f}")
        if balance < args.balance_min:
            bad.append(f"the balance is under ${args.balance_min:.2f}: below 0 every zone stops")
    if bill.get("AutomaticPaymentFailureCount"):
        bad.append("an automatic top-up failed")
    for b in bad:
        print(f"ALARM: {b}")
    return 1 if bad else 0


def parser():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--account-key-file", required=True, help="private file with the account's key")
    p.add_argument("--record", default=RECORD, help=f"the list of our zones ({RECORD})")
    sub = p.add_subparsers(dest="what", required=True)
    m = sub.add_parser("make", help="create empty zones")
    m.add_argument("--count", type=int, required=True)
    m.add_argument("--origin-host", required=True, help="the server's --cdn-origin-host")
    m.add_argument("--cap", type=size, default=size("1GB"), help="cap until a project has it (1GB)")
    m.add_argument("--apply", action="store_true")
    k = sub.add_parser("key", help="make the server's key")
    k.add_argument("--out", required=True, help="new private file for it")
    k.add_argument("--days", type=int, default=365)
    k.add_argument("--server-ip", action="append", help="only from this address; may be repeated")
    k.add_argument("--apply", action="store_true")
    f = sub.add_parser("forget", help="take zones deleted at Bunny off the record")
    f.add_argument("--zone", type=int, action="append", required=True, help="its id; may be repeated")
    f.add_argument("--apply", action="store_true")
    c = sub.add_parser("check", help="exit 1 if something needs the operator")
    c.add_argument("--free-min", type=int, default=3)
    c.add_argument("--key-days-min", type=int, default=30)
    c.add_argument("--balance-min", type=float, default=20.0)
    return p


def main(argv, base=API):
    args = parser().parse_args(argv)
    try:
        api = Api(read_private(args.account_key_file), base)
        if args.what == "make":
            return make(args, api)
        if args.what == "key":
            return make_key(args, api, base)
        if args.what == "forget":
            return forget(args, api)
        return check(args, api)
    except Stop as e:
        print(f"cdn-zones: {e}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
