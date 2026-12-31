# The public files address: switching it on, and off again

`https://<project>.files.<platform>/<bucket>/<key>`: the host serves the objects a project declares public
(`[storage.public]` in its `jkbase.toml`) straight from the object store. The design is in
`static-edge-cdn-design.md`, "Public files"; the code is in `jkbase-proxy/src/files/` and
`jkbase-storage/src/objectstore_service/public_files.rs`. The tenant's view is in
[guide/public-files.md](guide/public-files.md).

**On the hosted platform it is on** (since 2026-12-30). What follows is for switching it on, checking it and taking it
back on another server, or again. Every step on production needs the platform owner's yes.

On a server you set up it is **off by default**. Off, `<project>.files.<platform>` is a name nobody has (404) and no certificate is
ordered.

## Flags

| Flag | Environment | Default |
|---|---|---|
| `--files-address` | `JKBASE_FILES_ADDRESS=true` | off |
| `--files-read-mibps` | `JKBASE_FILES_READ_MIBPS` | 32: MiB a second read from disk, per project |
| `--files-read-iops` | `JKBASE_FILES_READ_IOPS` | 128: disk reads a second, per project |

The two limits count only what isn't in memory already, lookups included, and come on top of the static edge's own
(sums under "Limits"). 0 lifts one.
It works whatever `--static-edge` says.

## Before: does anybody have the name?

`files` and `signed` are reserved: no new project or domain can take them. One that did before keeps
`files.<platform>`; the files address only takes the names *below* it. Look, for both names:

```bash
for n in files signed; do curl -s "https://$n.<platform>/"; echo; done
```

- `project not found: 'files'`: nobody has it, and nobody can take it any more.
- Anything else: a project of that id has it, or one that added it as a domain. It then needs a DNS record of its
  own, created first (below), to keep working. A page there can set cookies that browsers also send to the names below it. The files
  address reads and sets none, but ask the owner to move before switching on.

On the host, `<data-dir>/hosting/files` and `<data-dir>/objectstore/files` (and `signed`) exist only if a
project of that id was deployed or stored something.

## The DNS record

`*.files.<platform>`: an `A` record to the server's public IPv4, **not proxied**, no `AAAA`.

**Only if somebody has `files.<platform>`**, create that same record for `files.<platform>` itself **first**. As
soon as anything exists below `files.`, the platform's own `*.<platform>` no longer answers for it, and its owner
would lose the name.

Then check from outside:

```bash
dig +short A any-name.files.<platform>
```

**The certificate comes after the record, never before.** The server orders `*.files.<platform>` by a DNS
challenge at `_acme-challenge.files.<platform>`, which is itself a name below `files.`. So it first asks the DNS
provider for the `*.files.` record, and orders nothing until it is there. A DNS provider that can't list its records
(RFC 2136) can't be asked, so with it nothing is ordered. If `files.<platform>` has no record of its own, the log
says so in a warning, and the order goes ahead: that is fine when nobody has the name.

A failed or hanging order holds up no other certificate. One that hangs is given up after five minutes. It is tried
again every few minutes, backing off as it fails. A certificate due for renewal serves until the new one is there, also
after a restart.

`*.signed.<platform>` works the same way, but nothing switches it on yet. Don't create its record now.

## Switching on

1. The record, checked as above.
2. Set `JKBASE_FILES_ADDRESS=true` and restart the server. **A restart ends running builds:** look for some first.
   Every later restart also cuts downloads that take more than 5 seconds longer, and up to a minute of bytes sent
   may go uncounted.
3. The log says `files address on`. `files address off` comes with the reason; everything else runs as before.
4. Wait for the certificate:

```bash
curl -sI "https://any-name.files.<platform>/"     # 404 over a valid certificate
```

Until it is there, browsers refuse the name's certificate. The log names the record if it is missing.

## Checks after

With a test project that has a public prefix `pub/` in bucket `assets`, and a private object beside it:

```bash
F=https://<project>.files.<platform>
curl -sI "$F/assets/pub/a.txt"                # 200, content-security-policy: sandbox, nosniff
curl -s -r 0-9 "$F/assets/pub/a.txt" -D -     # 206
curl -s "$F/assets/private.txt" -D -          # 404, cache-control: private, no-store
curl -s "$F/assets/pub/no-such-file" -D -     # the same 404, byte for byte but the date
curl -s "$F/assets/pub/a.txt?x=1" -D -        # 400
```

The project's VM must still be asleep if it was, and its usage must show the bytes a minute later. The log line
`files address counters (tick)` gives, per minute, how many answers were `served`, `limited` (refused at a
limit), `failed` (the store or disk; must be 0), `too_slow` (visitors cut off) and `replaced` (slow downloads ended to
let another in).

Other names must answer as before: a project's site, `api.`, `storage.`, and `files.<platform>` if somebody has it.

## Going back

0. With the CDN on, first take that back (`cdn-operations.md`, "Going back"): the server refuses to start with it and
   without the files address.
1. Set `JKBASE_FILES_ADDRESS=false` and restart. The names are nobody's again, and nothing renews the
   certificate. Nothing is written anywhere, so there is nothing to undo.
   Limits set for single projects stay in their quotas. A server from before there were such limits ignores them,
   and drops both from a project's quota whenever it writes it, whatever limit is being set. After going forward again,
   look at `jkbase quota --project <project>` and set them anew where they are gone.
2. Leave the DNS records. To remove them after all, take `*.files.<platform>` away first, and
   `files.<platform>`, if there is one, last, once no `_acme-challenge.files.<platform>` record is left either.

To take one project's files off, its owner removes the prefix from `[storage.public]` and deploys. The address
refuses them from then on, and downloads under way end within seconds. Browsers keep what they have for as long as its
`Cache-Control` said.

Deleting a file does the same without a deploy: new requests get 404, and downloads of it end within seconds. Overwriting
one doesn't end anything: downloads under way finish with the version they started with.

## Limits

| Limit | Value | Past it |
|---|---|---|
| Requests, per project | 500 a second, ten times that at once after a quiet spell; 404s count. Operator-set | 429 |
| Downloads at once | 1024 per project (operator-set), fewer as the 8192 in all fill | a slow one ends, or 503 |
| Lookups at once | 4 in all, projects in turn; one project has 4 lookups and reads waiting or running | they wait |
| Stores being opened for visitors | 2 at once per owner, over all its projects; in all 8, and 32 more that take over 2 s | they wait |
| Memory for the lists of parts of the files being sent | 32 MiB per project, less as the 256 MiB in all fill | 503 |
| Wait for the store and the disk | 30 s | 503 |
| The visitor takes | at least 64 KiB a minute | the connection is closed |
| The project's monthly bandwidth | its cap; these bytes count towards it | 402, and running downloads end |

- **One project's own limits.** The platform operator can set both for a project, without a restart; it takes effect
  within 5 seconds:

  ```bash
  jkbase quota --project <project> --set-files-requests-per-sec 2000 --set-files-downloads 4096 --admin-token <token>
  ```

  Requests take 1 to 50000 a second, downloads 1 to 8192; `0` returns the default. Tenants can't set either. Under a
  lowered limit running downloads go on. Once the project is asked for another, its slow ones end, without a new one
  in their place, until it is down to the limit; while too few are slow, new ones get 503.
- **Downloads at once.** A project may hold the same part of its 1024 as is free of the 8192: with half of all taken, 512.
  At that point, a new download takes the place of the project's slowest one that took less than 32 KiB a second over
  the last 30 seconds it kept the server waiting. If the project has none, the place comes from the project with the
  most downloads, if that has over twice as many and the new one's project holds less than its whole limit. Without a
  slow one the answer is 503. The server looks for slow ones once a second per project, so one that has just become slow
  may make room a second later. While there is room, nobody is ended for being slow, down to the 64 KiB a minute.
  A project with a limit of its own shares the same way: even at 8192 it holds at most half of all.
- **A stranger can still hold one project's downloads.** At the default limit, about 35 new stalled connections a
  second, each opened again before its first 30 seconds are over, keep all its places, as none of them counts as slow
  yet; a higher limit takes more in proportion. Nor does anything end a visitor who still waits for a lookup. That
  project's visitors then get 503. Other projects keep places of their own, but fewer, as everybody's allowance shrinks
  with what is taken in all: one project at the default limit takes about a ninth off it, one at 8192 half.
- **Opening a store.** A project's index is opened at its first request after a restart. An upgrade
  (`tools/deploy-server.sh`) leaves the open ones needing no repair. After a crash or a power loss, for one the upgrade
  had no time for, or after any other restart that didn't get all VMs to sleep in time, a large index is read from end
  to end first, which can take minutes. That happens apart from the lookups, so others don't notice, and
  costs the project nothing of its disk allowance. Its own visitors wait, up to the 30 s, then get 503; its running
  downloads end after the same wait. One that can't be opened is tried again after 30 seconds to 10 minutes; one that is
  only just being closed, after a second.
- **One owner's slow stores hold up that owner's others, not anybody else's.** With two of them being repaired, visitors
  of its other projects *whose store isn't open yet* wait their turn, first asked, first served, and get 503 after 30 s. So a stranger can
  hold back one of them by asking for the others first. A store that never finishes opening, as on a failing disk, keeps
  its place until the next restart.
  To hold up other owners' projects, 20 owners must each have two long repairs running at the same moment. Owners are
  accounts: somebody with 20 of them, all with huge indexes, can still do it after a crash. Open stores are never
  affected, and a project's own S3 requests open its store without waiting for a turn.
- **While a store is being opened, a public prefix shows.** A key under it that doesn't exist answers 503 then, as the
  host can't tell yet, and one outside it 404 as always. So who guesses a bucket and prefix learns that the project
  declared it public, which the first file there would tell as well. It says nothing of which files exist, or of anything
  private.
- **With the static edge on, a project has both sets of limits.** Together: 64 MiB and 256 reads a second from disk
  (32 and 128 each), 32 MiB of chunks in memory (16 each). For all projects: 256 MiB of chunks (128 each) and 36 threads
  reading (16 each, and 4 for lookups).

## On the CDN

A project can be served through the CDN under the same address (`cdn-operations.md`, "The files address on the CDN"). The rules
about what is public and the headers are the same. The limits above then hold only for whoever still comes directly.

## Before a project's launch

- **Its installer must retry 429 and 503**, after the seconds in `Retry-After`, and resume with `Range` and
  `If-Range` what broke off.
- **Its bandwidth cap must fit.** 100 GiB is about 88 installs of 1.22 GB; past the cap everything gets 402.
- **Warm up.** Nothing is in memory after a restart or an upload, and the first of many downloads at once wait for a
  hard disk at 128 reads a second; past 30 s they get 503. Download each file once beforehand.
- **A stranger can use up the project's requests a second** (500 unless raised), with made-up names too, and its visitors then get
  429. Other projects don't notice.
