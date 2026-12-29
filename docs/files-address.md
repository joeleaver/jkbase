# The public files address: switching it on, and off again

`https://<project>.files.<platform>/<bucket>/<key>`: the host serves the objects a project declares public
(`[storage.public]` in its `jkbase.toml`) straight from the object store. The design is in
`static-edge-cdn-design.md`, "Public files"; the code is in `jkbase-proxy/src/files/` and
`jkbase-server/src/objectstore_service/public_files.rs`. Every step on production needs Joe's yes.

It is **off by default**. Off, `<project>.files.<platform>` is a name nobody has (404) and no certificate is
ordered.

## Flags

| Flag | Environment | Default |
|---|---|---|
| `--files-address` | `JKBASE_FILES_ADDRESS=true` | off |
| `--files-read-mibps` | `JKBASE_FILES_READ_MIBPS` | 32: MiB a second read from disk, per project |
| `--files-read-iops` | `JKBASE_FILES_READ_IOPS` | 128: disk reads a second, per project |

The two limits count only what isn't in memory already, and are apart from the static edge's own. 0 lifts one.
It works whatever `--static-edge` says.

## Before: does anybody have the name?

`files` and `signed` are reserved: no new project or domain can take them. One that did before keeps
`files.<platform>`; the files address only takes the names *below* it. Look, for both names:

```bash
for n in files signed; do curl -s "https://$n.<platform>/"; echo; done
```

- `project not found: 'files'`: nobody has it.
- Anything else: a project of that id has it, or one that added it as a domain. Its DNS record below is then
  what keeps it working. A page there can set cookies that browsers also send to the names below it. The files
  address reads and sets none, but ask the owner to move before switching on.

On the host, `<data-dir>/hosting/files` and `<data-dir>/objectstore/files` (and `signed`) exist only if a
project of that id was deployed or stored something.

## DNS records, in this order

All `A`, to the server's public IPv4, **not proxied**, no `AAAA`:

| | Name | Why |
|---|---|---|
| 1 | `files.<platform>` | As soon as anything exists below `files.`, the platform's own `*.<platform>` record no longer answers for `files.<platform>`. Without its own record, whoever has that name loses it |
| 2 | `*.files.<platform>` | The files addresses |

Then check both, from outside:

```bash
dig +short A files.<platform>; dig +short A any-name.files.<platform>
```

**The certificate comes after the records, never before.** The server orders `*.files.<platform>` by a DNS
challenge at `_acme-challenge.files.<platform>`, which is itself a name below `files.`. So it first asks the DNS
provider for both records, and orders nothing until both are there. A DNS provider that can't list its records
(RFC 2136) can't be asked, so with it nothing is ordered.

A failed or hanging order holds up no other certificate. It is tried again every few minutes, backing off as it fails.

`*.signed.<platform>` works the same way, but nothing switches it on yet. Don't create its records now.

## Switching on

1. The two records, checked as above.
2. Set `JKBASE_FILES_ADDRESS=true` and restart the server. **A restart ends running builds:** look for some first.
3. The log says `files address on`. `files address off` comes with the reason; everything else runs as before.
4. Wait for the certificate:

```bash
curl -sI "https://any-name.files.<platform>/"     # 404 over a valid certificate
```

Until it is there, browsers refuse the name's certificate. The log names a missing record.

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
limit), `failed` (the store or disk; must be 0) and `too_slow` (visitors cut off).

Other names must answer as before: a project's site, `api.`, `storage.`, and `files.<platform>` if somebody has it.

## Going back

1. Set `JKBASE_FILES_ADDRESS=false` and restart. The names are nobody's again, and nothing renews the
   certificate. Nothing is written anywhere, so there is nothing to undo.
2. Leave the DNS records. To remove them after all, take `*.files.<platform>` away first and
   `files.<platform>` last, once no `_acme-challenge.files.<platform>` record is left either.

To take one project's files off, its owner removes the prefix from `[storage.public]` and deploys. The address
refuses them from then on, and downloads under way end within seconds. Browsers keep what they have for as long as its
`Cache-Control` said.

## Limits

| Limit | Value | Past it |
|---|---|---|
| Requests, per project | 500 a second, 5000 at once after a quiet spell; 404s count | 429 |
| Downloads at once | 1024 per project, 8192 in all | 503 |
| Wait for the store and the disk | 10 s | 503 |
| The visitor takes | at least 64 KiB a minute | the connection is closed |
| The project's monthly bandwidth | its cap; these bytes count towards it | 402, and running downloads end |
