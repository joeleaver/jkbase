# The static edge: switching it on, and off again

The proxy answers static files itself, without the VM (`static-edge-cdn-design.md`, Part A).

**Where the hosted platform stands:** on for every project since 2026-12-29, with compression of static files since
2026-12-31. To take it back, see "Going back". The rest of this page is for another server, or for switching it on again.
Every step on production needs the platform owner's yes. Project names are kept out of this file.

## The switch

`/static-edge` on the control API, for the operator only (`X-Admin-Token`, besides the usual login). It
takes hold at the next request, needs no restart, and is stored, so a restart keeps it.

```bash
curl -s https://api.jkbase.app/static-edge -H "Authorization: Bearer $TOKEN" -H "X-Admin-Token: $ADMIN"
```

`PUT` changes only what its JSON body names, all of it or nothing, and answers with the whole state:

| Body | Effect |
|---|---|
| `{"projects": {"shop": "edge"}}` | the proxy answers this project's static files |
| `{"projects": {"shop": "vm"}}` | its VM does, whatever everyone else gets |
| `{"projects": {"shop": "default"}}` | it goes with everyone again |
| `{"everyone": "edge"}` | the proxy answers for every project not named |
| `{"everyone": "default"}` | as the server's flags say (by default: the VM, with a sample compared) |
| `{"uncompressed": true}` | the proxy sends files as they are and makes no compressed copies. Those there are stay for `{"uncompressed": false}` |
| `{"stopped": true}` | **off for all, at once**, comparisons too. The rest is kept for `{"stopped": false}` |

`available: false` in the answer means this server has no edge: `--static-edge off`, or it couldn't start
(the log says why).

## Compression

Text, scripts, `.wasm` and the like go out compressed (Brotli or gzip) to browsers that accept it, once a background job
has made the copies. To turn it off for everyone, for instance if compressed answers are wrong:

```bash
curl -sf -X PUT https://api.jkbase.app/static-edge -H "Authorization: Bearer $TOKEN" -H "X-Admin-Token: $ADMIN" \
  -H 'Content-Type: application/json' -d '{"uncompressed": true}'
```

Files then go out as they are and no new copies are made. It takes hold at the next request, without a restart, and is
stored. `{"uncompressed": false}` turns it on again and uses the copies that are still there. The proxy keeps answering
static files either way; to stop that too, use `{"stopped": true}`.

## Going back

1. One project misbehaves: set it to `vm`. Anything wider, or unsure: `{"stopped": true}`. The next request
   takes the path it takes today, waking the VM if it sleeps. Downloads the proxy is already sending go on.
2. The API can't be reached: start the server with `--static-edge off` (`JKBASE_STATIC_EDGE=off`). That is a
   restart, which ends running builds.
3. Browsers need nothing. The proxy's `ETag`s are its own, so a file kept from the proxy is fetched again
   from the VM once. A redirect to a folder is cached for an hour either way, and is the same.

There is no data to undo. The edge writes two things. Compressed copies, in `hosting/<project>/compressed/`:
an older server ignores them, and deletes them with the project; those of versions pruned meanwhile go after
the next upgrade. By hand, that folder may be deleted at any time. And the switch, which is kept in the table `mail_global`,
which older servers have too, so they start on this store and go on copying it off the host. They ignore the
switch; after the next upgrade it holds again, except for projects deleted in between. A server from before
compression that is told to change the switch forgets `uncompressed`: set it again after the upgrade.

## A sleeping site at the edge's limits is woken, not refused

The first plan was to answer 503 there, so that a flood at the edge can't become a flood of wakes. Waking won:

- The limit on open answers is partly shared: 512 per project, 8192 in all. With 503, sixteen projects full of
  slow downloads would take every other tenant's sleeping site down.
- It gives an attacker nothing new. Anyone can wake any site today, and still can with a request the edge leaves
  to the VM, such as a `POST`. Each project's VM boots once at a time, waits 5 s after a failed boot, and isn't
  woken over its bandwidth cap (402). There is no limit on wakes across the host, today or after this.
- One flooded project stays within its own share, so the others' sites are still served asleep.

## Switching it on, on a server

Before the first switch:

- The release is live with its flags unchanged, `GET /static-edge` says `available: true`, and `{"stopped": true}`
  then `{"stopped": false}` were tried once, while nobody is served yet.
- Deploy, rollback, delete, sleep, wake, bandwidth cap, own domains and headers, large files, the switch, a restart and
  floods have been tried on a test host with real VMs.
- A probe from outside has recorded every page to be checked, as the VM serves it.

Then switch project by project:

| Step | What | Until |
|---|---|---|
| 1 | One little-visited static-only project of your own. Check it by hand (below) | 15 minutes |
| 2 | The rest of your own: static-only ones, then those with an app, the console and landing page last | three clean hours, counted from the last switch |
| 3 | `{"everyone": "edge"}` | watched closely for an hour, then hourly for a day |

A project with no recorded deployment stays on its VM in every step: one not deployed or rolled back since the server
began to record them. Its answers are right, no counter shows it, and its next deploy records it (a restart does not).
An answer from the VM there is no reason to go back. After step 3 this also works the other way: a deploy of such a
project puts it on the proxy by itself. The log names it (`served deployment committed`), and whoever watches adds it to
the probe in the same round.

Before switching a project, fetch all its pages and files and keep status, headers and a checksum of each body; fetch
them again right after. Fetch without `Accept-Encoding`. Only `ETag`, `Last-Modified`, `Vary` and `Date` may differ. Any
other difference: that project goes back to its VM until it is explained.

By hand, right after each switch: a page, a script, a missing file and part of a large file are right, and `served` goes
up. A project that sleeps answers without starting its VM; if it has an app, a page starts it.

Three hours at night show wrong answers and errors. They don't show busy hours, or memory that grows slowly: that is
what the day of watching after step 3 is for, and a finding then still means going back.

## What to watch

The log line `static edge counters (tick)`, each minute when there is something to count:

- `served`: answers sent by the proxy.
- `limited`: left to the VM at a limit, or because the lookup took over a second (five if the VM sleeps).
  A few are normal on hard disks. A steady stream means the edge is too small or the disks too slow.
- `too_slow`: visitors cut off for taking less than 64 KiB a minute. Should be rare.
- `mismatched`: only for requests still compared. **Any one that isn't explained stops the rollout.**
- `declined_no_tree`, `declined_tables`: a deployment the proxy can't read. Should be 0.

Also each switched project's bandwidth, which should go on as before: what the proxy sends counts like what
the VM sent.

### Clean

An hour is clean when all of this holds. Anything else restarts the three hours, once explained.

| What | Limit |
|---|---|
| Probe from outside, every 5 minutes: status, type and bytes as recorded before the switch | no wrong answer; no address failing twice in a row |
| Probe: first byte | under 1 s, for 99 of 100 |
| `served` | over 0 in every 10 minutes (the probe alone sees to that) |
| `mismatched`, `declined_no_tree`, `declined_tables` | 0 |
| `limited` | at most 1 % of `served`, and never over 10 % for 10 minutes (counted once there are 100 requests) |
| `too_slow` | at most 5 |
| Errors of the target `static_edge`, panics, restarts of the server | none |
| The server's memory | at most 300 MiB over what it was before the switch, and level in the last hour |

**Go back at once**, without waiting for an explanation: a wrong or stale page, another project's content, a
panic, memory still climbing past the limit, or 5xx answers as in the last row of
the next table.

### TLS and the hard disks

A test host with plain HTTP and an SSD shows neither. So step 1 is the first look at both, and its 15 minutes don't end
before every row here was read once. "Usual" is the hosted platform on 2026-12-26 to 28, before any switch; take your
own server's figures the same way.

| What | How | Usual | Look into it, switch nothing more on | Go back |
|---|---|---|---|---|
| First byte of a page the proxy hasn't read yet | the probe's first round after each switch | not measured | over 1 s | over 5 s, on two addresses or twice on one |
| First byte after that | the probe's later rounds | under 1 s | over 1 s for more than 1 in 100 | over 3 s for more than 1 in 20 of the last 30 minutes' answers (in step 1: of all so far) |
| Disk busy (`%util` of the busier disk) | `iostat -dxy sda sdb 60`; today so far, in 10-minute averages: `sar -d -p` | median 15 to 18 %, 95 % of the time under 31 %, highest 52 % (10-minute averages) | over 60 % for 10 minutes | over 80 % for 10 minutes, with more read (`rkB/s`) than in the hour before the switch (`sar`) |
| `TLS handshake failed` in the log | count over the last hour, and since the switch: a quarter of an hour may hold a quarter of the limits | 64, highest 176 (scanners) | over 200 in an hour | over 400 in an hour, or the probe fails a handshake twice in a row |
| 5xx answers | the probe | none | one: ask that address again at once | two in a row on one address, or on two addresses in one round |

The watching session reads all of these, in the same rounds as the rest ("Who").

Before going back for the disks, see that no build or backup is running: those read and write far more than
static files do. If one is, wait for its end and read again; if the sites are slow meanwhile, go back anyway.

### Who

One operator flips the switch and goes back when told. A second watches: the probe every 5 minutes, the log and the
memory every 15 in the three hours and the hour after step 3, then hourly. Either may call for going back; neither needs
the other's agreement for it. Nobody restarts the server for this.

### The command that turns it off

```bash
curl -sf -X PUT https://api.jkbase.app/static-edge -H "Authorization: Bearer $(cat ~/.jkbase/credentials)" -H "X-Admin-Token: $(cat ~/.jkbase/admin-token)" -H 'Content-Type: application/json' -d '{"stopped": true}'
```

It answers with the state, `"stopped":true` in it. Then see that `served` stops rising within a minute.

## What changes for visitors and tenants

- A static page of a sleeping project comes at once, without a wake. If the project has an app, the page
  wakes it in the background.
- `ETag` and `Last-Modified` differ from the VM's: the first visit after a switch downloads files again.
- A visitor who takes less than 64 KiB a minute, a paused download for instance, is cut off. The browser
  can resume it.
- Compressed files (see "Compression") go out once the background job has made the copies. Until then, and from the VM, they go out as they are. When a file's
  copies are there its `ETag` changes once; from then on it stays the same for as long as the content does,
  across deploys. The copies of the live version count as storage, the bytes sent as bandwidth.
- A deploy with a site or route prefix over 256 characters is refused.
