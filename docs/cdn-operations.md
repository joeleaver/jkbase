# Operating the CDN

The design is in `static-edge-cdn-design.md`, "The CDN" to "Paying for CDN traffic". This is how to run it. The
code: `crates/jkbase-cdn` (the provider), `crates/jkbase-control/src/cdn` (zones and budgets),
`crates/jkbase-server/src/boot/cdn.rs` (start), `tools/cdn-zones.py` (the operator's part).

Off by default on a server you set up. The hosted platform has had it configured since 2026-12-30; a project goes on it only
when the operator gives it a budget. It carries the files addresses (`files-address.md`) and nothing else; how the two fit
together is at the end, "The files address on the CDN". What a tenant sees is in [guide/public-files.md](guide/public-files.md#the-cdn).

## What protects what

| | |
|---|---|
| Other projects in the provider account | The server's key opens the pool's zones and nothing else, and can't create or delete. The server acts only on zone ids entered in its own records, and writes to one only after it was found unused |
| The money | The project's budget: the server blocks the zone when it is used up. Behind it each zone's monthly cap at the provider, for when our server is down. Both act late |
| One tenant from another | A zone goes to one project, once. Afterwards it is parked and never used again |

The provider tops up the account by itself, so **the caps are the only limit it knows on spending.** 0 means "no limit" there;
neither the server nor the script can send it.

### Past the budget

**A budget is not a hard limit, and nobody should be told that it is.** What is sent between reaching it and the
stop is billed too. Two things stop a zone:

1. The server reads each zone's usage every minute (`--cdn-poll-secs`; every five for a zone that was quiet for an hour
   and is under half its budget). At the budget it blocks every request by a rule and lowers the cap to what is
   left. This is the main stop. It is as late as the provider's statistics are: in one small test they were complete
   63 seconds after the last byte, which is no promise. The block itself took up to 5 seconds, lifting it up to 7. At 10 Gbit/s two minutes are 150 GB, $1.50 to $9.
2. The provider's own cap, for when the server or its polling fails. **It is late:** measured once, a zone was
   stopped 17 minutes after passing its cap. That is one measurement, not a bound.

What 17 minutes cost, if only the second works, at list price, in the cheapest region and the dearest:

| Speed of all visitors together | Sent past the cap | $0.01/GB | $0.06/GB |
|---|---|---|---|
| 1 Gbit/s | 130 GB | $1.30 | $7.70 |
| 10 Gbit/s | 1.3 TB | $13 | $77 |
| 100 Gbit/s | 13 TB | $130 | $770 |

Nothing at Bunny slows this down without also slowing an honest launch, so **all its limits are set to off**:

- Connections and requests are limited per address. A school, an office or a mobile carrier is one address, and a
  crowd that comes from many addresses, honest or not, passes such a limit anyway.
- Speed per connection would slow every honest download of a game of gigabytes, and more connections make up for it. Bunny's
  own descriptions of this setting contradict each other.
- A cap set below the budget would stop an honest project short of what it was given, and saves little at the speeds
  that matter: at 10 Gbit/s, 5% of 2 TB is 80 seconds.

**Before you give a customer a budget,** decide whether the amounts above are acceptable. What bounds the loss for sure
is the account's balance: keep it, and the automatic top-up, at an amount you can afford to lose.

## Setting up

**First, on the server and in DNS, in this order:**

1. The files address, working by itself (`files-address.md`): the record `*.files.<platform>`, then `--files-address`,
   then its certificate.
2. `cdn-origin.<platform>`, where the zones fetch from: an `A` record to the server's public IPv4, **not proxied**, no
   `AAAA`. `*.<platform>` may answer for it already; its own record keeps it right if that one is ever changed or
   proxied. It needs no certificate of its own, the platform's wildcard covers it. The name is reserved; a project or domain that
   has it from before must give it up, or the server refuses to start.
3. The settings the server needs besides the CDN's own two: `--tls`, `ACME_DNS_PROVIDER=cloudflare` (the default) and
   `--cloudflare-token-file` with `--cloudflare-zone-id`, the ones the certificates use. The token needs no more rights
   than for those: edit DNS in that one zone.

No records are made by hand for projects: the server makes and removes them.

**Then the zones,** with the account's own key, on the operator's machine, never on the server. Put it in a file only you can read
(`chmod 600`). Each command changes nothing until you add `--apply`.

1. Create zones. Each gets its cap in the call that creates it.
   ```bash
   tools/cdn-zones.py --account-key-file KEYFILE make --count 10 --origin-host ORIGIN --apply
   ```
   `ORIGIN` is `cdn-origin.<platform>`. The server accepts no other.
   The ids go into `~/.config/jkbase/cdn-zones.json` (`--record`). **Keep and back up that file:** it is what tells
   our zones from the account's others. If the command stops, run it again: it finishes what it began.
2. Make the server's key, for exactly those zones, for a year.
   ```bash
   tools/cdn-zones.py --account-key-file KEYFILE key --out server-key --apply
   ```
   It is tried at once on every other zone in the account, reading only, and deleted again if one opens. With
   `--server-ip ADDRESS` the key works from the server alone, and that trial can't be made here: on the server, read
   a zone outside the pool with the key and expect 403.
3. Install the key on the server as a root-only file (mode 0600, owned by root), and delete your copy. Set both of:
   ```
   JKBASE_CDN_KEY_FILE=/path/to/key
   JKBASE_CDN_ORIGIN_HOST=ORIGIN
   ```
   Without them nothing of the CDN runs. With only one, a key file that others can read, or something from the first list
   missing, the server refuses to start and says what. It doesn't look at DNS then.
4. After the restart, enter the zones. The server reads each first and refuses one that has no cap or is in use.
   The `jkbase cdn` commands that change something take the admin token, as `--admin-token` or `JKBASE_ADMIN_TOKEN`.
   ```bash
   jkbase cdn zones --add ID,ID,…
   jkbase cdn zones
   ```

## A project's budget

```bash
jkbase cdn budget --project NAME --set 2TB     # in force at the zone when it returns
jkbase cdn on --project NAME
jkbase cdn --project NAME                      # what the owner sees too
```

- It starts at none, and only the platform admin sets it. It counts what the CDN delivers and what it fetches from us.
- **Raising it changes only the zone's cap.** Nothing is purged and nothing pauses. If the project was already
  cut off, it serves again before the command returns, with its cache; only if a changed or deleted file was still to
  be purged is the cache emptied first. If the provider can't be reached the command fails and says so: the budget is
  recorded, and tried again at every look.
- For scale: a game of 1.22 GB is 1 TB for about 820 installs.
- Owners are warned at 50, 80 and 95%, and at 100% when service stops, and when the budget ends within 24, 6 or 1
  hours at the latest speed. Each once per month, and again after a raise. Every warning says how old its figures
  are. **When the provider's figures stand still there is no speed**, and it says "no fresh figures": that is not "no
  traffic". **jkbase can't mail or message owners yet**, so warnings appear only
  in the console (Storage tab), `jkbase cdn`, the API and the server log. For a launch, watch it yourself and leave room.

## Alarms

Run daily, on the operator's machine:

```bash
tools/cdn-zones.py --account-key-file KEYFILE check    # exit code 1 if anything needs you
```

**The server's own alarms are mailed** by the check outside the server that also asks for the backups' ([keeper.md](keeper.md),
"How a person hears"): it asks once a day, so allow for a day, and it hears nothing while backups are off. It is told what is wrong,
never which zone or project: those are in the log and in `jkbase cdn zones`. `jkbase backup-status` shows the same. What
the records show (a hold, damaged records, zones in use without a key) is told until it is put right; what was seen once, and a restore
on a server without a key, for three days. A zone whose project is switched off isn't in use.

The script reports few free zones, a zone without a cap, a key about to expire or older than the newest zones, a low balance
and a failed top-up. After a restore, see also "After restoring the control store". **A balance below zero stops every zone in the account, other projects' included.**

In the server's log, all starting with `cdn:`:

| Text | Do |
|---|---|
| `ALARM: usage can't be read` | For 15 minutes or more, only the caps have held. Check the provider's status and the key |
| `the zone pool runs low` | Make zones, a new key, and enter them |
| `ALARM: the provider stopped a zone that is below its cap` | Usually the balance. The owner sees "stopped by the provider". When it is back its cache is emptied |
| `stopped the zone at its monthly cap, though by our figures` | The figures are behind. Raise the budget, or let it be |
| `a zone had no limit at all` | It was set again. Find out who removed it |
| `a zone isn't as we set it` | It was set again. If it comes back, compare the provider's settings with `bunny/settings.rs` |
| `ALARM: THE ZONE STILL SERVES` | Neither the block nor the lower cap was taken. Block it in the provider's dashboard now |
| `ALARM: a zone's row can't be read` | "Damaged records" |
| `everything in the zone is purged instead` | Nothing: the list of its purges was damaged, and is made anew |
| `ALARM: a zone's purges can't be read` | They couldn't be made anew either. Deleted files may still be served from it: purge the whole zone in the dashboard, and mend the store |
| `ALARM: the CDN is held` or `the CDN is held after a restore` | "After restoring the control store" |
| `ALARM: the mark that shows a restore can't be written` | Mend the disk or the permissions of the data directory, **before the next restart**, which would hold the CDN. It goes on by itself |
| `ALARM: a deleted project's name is free` | "Deleting a project", the last paragraph; if it names damaged records, "Damaged records" |
| `a zone can't be kept while held` | The text says what couldn't be told or done. The zone is stopped until the resume |
| `ALARM: a zone's cap is above the restored budget` | Its budget was raised since the copy, or somebody set the cap by hand. Set the budget |
| `ALARM: a zone had no limit at all when the records were restored` | It got the restored budget's. Find out who removed it |
| `ALARM: our records call a zone free that isn't` | It is parked. "After restoring the control store", step 2 |
| `ALARM: zone … is out of use by our records`, or `isn't blocked or has a hostname` | It may not be ours, so the server left it alone, and nobody meters it. Find out whose it is; stop it as in "After restoring the control store", step 2. Said every 5 minutes until then |
| `a zone was open that by our records isn't in service` | It was ours and is stopped. After a restore: switch that project's CDN on again. Otherwise find out who opened it |
| `is the key another account's?` | No zone tried can be found with this key. Nothing was parked for it. Install the right key and restart |
| `part of this month's use can't be read` | "Damaged records" |
| `zones are in use and no --cdn-key-file is given` | Put the key back, or finish "Going back" |
| `PROJECT DELETE CLEANUP FAILED` naming `cdn zone` | The provider or DNS failed, or DNS has named the zone for over an hour. It is tried again; the text says what is wrong |

## Renewing the key, adding zones

A key can't be changed and expires, so both are one job: `make` if zones are needed, `key` with a new file name,
replace the file on the server, restart, `zones --add` the new ids. Then delete the old key in the provider's
dashboard. The old key works until then, so nothing is interrupted. The server's key file is read at start only.

If the key expires, zones go on serving within their caps, but budgets, purges and deletes wait. A deleted or
changed file may then still be served from the cache: renew in time.

## Deleting a project

Its zone refuses everything at once. DNS is pointed away, and after ten minutes, when no resolver has the old answer,
the hostname comes off; the zone is emptied, gets a new secret for fetching from jkbase and the lowest cap, and is parked. Its token key stays:
if this breaks off, it still tells that the zone is ours. Until then the
project's name can't be registered again; whoever deletes it is told so, with the time. This wait is planned and logged as
information, not as a failure. A restart begins the ten minutes anew. A hostname taken off while DNS still names the zone
could be claimed by another customer of the provider.

**A pool can run out this way**, as a parked zone is never used again: make new ones, a new key for the pool, and enter them. `jkbase cdn zones`
lists parked zones. Delete those at the provider when convenient, never earlier, and then take them off the
operator's record, or no new key can be made:

```bash
tools/cdn-zones.py --account-key-file KEYFILE forget --zone ID --apply
```

It forgets only zones on the record that the provider says are gone. The server notices too, at its next look, and stops asking for them.

A zone whose first check failed was never ours to change: the server writes nothing to it, and parks it if its project is
deleted. If it serves, the log says so at once. Look what it is before deleting it.

**If the zone's record is damaged,** the name stays taken until you set the zone aside ("Damaged records"). No other delete waits for it.

**Without a CDN key on the server,** a deleted project that has a zone keeps its name until the key is back; one without is deleted as ever. After a
restore, a zone that is free by the copy, or was entered after it was made, may have been given to the deleted project since and answer to its name.
Nobody can look without the key, so the name is freed all the same, and the log has an `ALARM` with the free ones (a warning if the copy has no zones
at all). Look at those, and at any zone missing from the records, in the provider's dashboard, and stop one in use as in "After restoring the control
store", step 2. With the key back, the server reports those on its records itself; a missing one only once it is entered again.

## Damaged records

**A zone's record.** Nobody watches that zone; the others go on. While there is one, no project gets a zone. If its project is deleted,
that name stays taken until the zone is set aside; other deletes go on. Whose it is stands beside the record too. Where that is missing,
as after a delete by an older server, any name freed meanwhile may be the one the zone answers to: the log has an `ALARM` with the zones'
numbers each time. `jkbase cdn zones` shows it as `damaged`. If no good copy of the store is at hand:

1. In the provider's dashboard, look whether the zone is in use. If it is ours: switch on its block rule, set its cap to 1 byte, take
   its hostname out of DNS, wait ten minutes, and remove the hostname.
2. `jkbase cdn zones --set-aside ID`. The server reads the zone and refuses while it isn't blocked with a cap of 1 byte, or still has a
   hostname; it changes nothing there. A server without a CDN key can't look: there, add `--checked-by-hand` once step 1 is done or the
   provider has the zone no more. The zone is then parked for good and never used again. What it used still counts for its project,
   if that is known.
3. Switch the project's CDN on again; it gets another zone.

**A record of use.** What can't be read counts as unknown, and `jkbase cdn` says "at least". A project it may concern is still stopped when
what is known reaches its budget, but gets no higher cap and isn't opened again until the month ends or the record is restored.

## After restoring the control store

A copy doesn't know what happened after it was made: zones given out, stopped or deleted, budgets lowered, files deleted. So the server
notices that its store is a copy, and **holds the CDN until you say `jkbase cdn resume`**. While held:

- **An honest project goes on.** Its zone serves if everything about it is right at the provider: open, with the key made for it, the project's
  files address as its only hostname, and our settings. Its cache is emptied first. If one of these can't be told or done, it is stopped.
- **Nothing is opened, given out, raised or let go.** `on` is refused; a higher budget is recorded and in force after the resume; hostnames stay
  on their zones, and a deleted project's name stays taken.
- **What stops or lowers acts at once:** the budget's end, `budget --set` to less or to 0, `off`, and deleting the project.
- A zone found blocked stays blocked. One that is ours and open, but not as it should be, or whose project is off by the copy, is stopped, and
  its visitors are led back to jkbase.
- **A zone that isn't surely ours is left alone**, serves on, and nobody meters it. You have to stop it (step 2).

A project may spend what its zone's cap shows: the server always sets the cap to the budget less what was used elsewhere, so that is never more
than the last budget, and may be more or less than the copy's. If it is more, or the zone had no cap, the log has an `ALARM`.
Once lowered while held, it isn't raised again before the resume.

**You learn of a hold** from the server's log (`ALARM: the CDN is held`, at the start and every 5 minutes), `jkbase cdn zones` and `jkbase cdn`,
and by mail ("Alarms").

### Ending it

1. `jkbase cdn zones`, and compare with the operator's own record (`~/.config/jkbase/cdn-zones.json`). Zones entered after the copy are
   missing: **the server can't see those, not even if they serve.** Enter them with `zones --add`; it refuses those in use, which go to step 2.
2. Look in the provider's dashboard at every zone that the server reports as not surely ours, and at those refused in step 1. One in use by us:
   - Switch on its block rule and set its cap to 1 byte. Never 0, which is no limit.
   - Note its usage this month: the restored records lack it.
   - Take its hostname out of DNS, wait ten minutes, then remove the hostname. Its project gets another zone later (step 5).
3. For **each** project with a zone, set its budget again, also if it is the same: `jkbase cdn budget --project NAME --set SIZE`. The copy's may be
   from before you lowered it. 0 for one that was stopped. Less for one with a zone from step 2, by what that used; what zones fetched from
   jkbase since the copy isn't counted either.
4. `jkbase cdn off --project NAME` for those switched off since the copy, and delete again the projects deleted since. Then:
   ```bash
   jkbase cdn resume
   ```
   It reads every zone, and refuses, saying why, while one is in doubt or can't be read, a record is damaged, or a budget is the copy's.
5. `jkbase cdn on` for those switched on since the copy. Then delete the zones from step 2 at the provider and `forget` them.

What was stopped or blocked opens by itself after the resume, within the budget from step 3.

### What counts as a restore

The database has a mark, and a file beside it, `<data-dir>/cdn-mark`, has the same. Every write to the CDN's records changes both.

| What happened | Held? |
|---|---|
| `restore-control`, on this machine or a new one | Yes |
| A copy put in the database's place, however new; also while held, or a second time | Yes, unless nothing of the CDN changed since the copy |
| The mark file is missing, damaged or another database's | Yes |
| A restart, a crash at any moment, an upgrade, an older server version for a while and back | No |
| A restart while the mark file can't be written (see below) | Yes |
| A first start, or one on a server that never used the CDN | No |
| **The whole disk or data directory put back, database and mark together** | **No: it can't be told.** Delete the mark file before the start |
| A crash within the moment between the two writes, and then a restore of the copy made just before that write | No |

Whatever isn't noticed is still caught in part: at the start, every hour, and before a stop is reported, the server reads each zone on record.
One that does more than its record allows is stopped if it is surely ours, else reported. But then the copy's budgets count at once.

**The mark file can't be written** (permissions, a failing disk; a full one doesn't stop it, except where files aren't changed in place, or the
file isn't there yet): the records are current, so everything serves on, but nothing is opened, given out, raised or let go until it can. The log says
`ALARM`, and it ends by itself once the cause is mended. **Mend it before you restart the server:** a file that is behind would hide a restore, so it
was removed, and a start without it holds the CDN until `jkbase cdn resume`.

## Going back

- One project: `jkbase cdn off`. Files come from jkbase again and count against its bandwidth. The zone stays the project's.
- Everything: switch each project off, wait until `jkbase cdn` says off for all, then remove both settings and restart.
  Don't remove them first: nobody would then watch the zones, and only their caps would hold.
- **Before going back to a server from before the CDN carried the files address, switch every project off and wait for "off".**
  Such a server refuses the zones' fetches and never purges a changed or deleted file.
- An older server version ignores the CDN's records, and so has the same effect as removing the settings. The CDN's tables stay in the
  store once this version has run. **A server from before joeleaver/jkbase#361 then makes no backups of the control store:** go back to one
  only for as long as it takes, and copy the store by hand with the server stopped. A later one copies the tables whole; how its
  copies are checked and restored: [keeper.md](keeper.md#after-going-back-to-an-older-server).
- Emergency, a zone must stop now: `jkbase cdn budget --project NAME --set 0`. It blocks the zone and sets the cap to 1 byte,
  each tried even if the other fails; either stops the zone. If one failed, the command says what holds. If neither
  did, or the server is down, do it in the provider's dashboard. **A server that runs opens a zone blocked by hand again** while its
  project has budget: set the budget to 0 too, before or right after the start.
- Stolen server key: delete it in the provider's dashboard first. It can raise caps and change the pool's zones, but
  touch no other. Then make a new one, install it and restart; differences are put right at the first look.

## The files address on the CDN

`<project>.files.<platform>` stays the address. Without the CDN, `*.files.<platform>` leads it to the server. Switched on, it gets
one record of its own, a CNAME to the project's zone, and the zone fetches from `cdn-origin.<platform>`. The code: `jkbase-server/src/cdn_files/`
(DNS, and which zone is whose), `jkbase-proxy/src/files/cdn.rs` (answering fetches), `jkbase-proxy/src/tls/cdn.rs` (certificates).

**A first upload of many files** (a game's install) keeps hard disks busy, as each file is on the disk before its upload is answered:
1,705 files, 1.22 GB together, uploaded six at a time to a server with two mirrored hard disks, took about 13 minutes and had
other work waiting for the disks about 30% of the time. Upload two at a time, at a quiet hour, and before switching on.

**Switching on** takes a few minutes, by itself: a certificate for that one name is ordered, uploaded, and only then DNS changed.
`jkbase cdn --project NAME` says what it waits for.

**DNS.** The server writes only names of the form `<project>.files.<platform>`, and changes only records with its own comment
(`jkbase cdn: kept by the server, don't edit`). If somebody else's `A`, `AAAA` or `CNAME` is at the name, it is left alone,
and the log and `jkbase cdn zones` say so: remove it by hand. This also holds up switching off, as the server can't know where it leads.
For a while a name may be a CNAME to `_direct.files.<platform>`. That is the server too: while a certificate's challenge
stands below a name, the wildcard doesn't answer for it (RFC 4592), and `_direct` has no record so that the wildcard does.
A record like that is harmless, also if it is left over.

**The certificate's key goes to the provider,** so it is never the wildcard's: each project has one of its own, in
`<data-dir>/certs/cdn/<name>/`, ordered when it is first switched on, renewed after 60 days, and kept when it is switched off. New
ones are limited to 25 a week, as Let's Encrypt gives a domain 50 a week in all, and take from the budget that tenants' own domains share.
At a limit the project waits and stays where it is.

**What a fetch gets.** On `cdn-origin.<platform>` a request without a valid zone secret gets 403, and nothing is looked up. With one it gets the public
files of that zone's project, whatever `Host` says; private files and signed ones are 404 as for anybody. A project without budget
left gets 503. The zones are held in memory and read anew every second; if that fails for 15 seconds, no fetch is served.

| Limit on fetches | Value | Past it |
|---|---|---|
| Requests, per project | 500 a second, 1000 at once after a quiet spell; ranges and 404s count | 503, `Retry-After` |
| Requests, all projects | 2000 a second, 4000 at once | 503, `Retry-After` |
| Downloads at once | 256 per project, 1024 in all, fewer as those fill | a slow one ends, or 503 |
| Memory for lists of parts | 32 MiB per project, 128 MiB in all | 503 |
| Disk reads, per project | as for visitors (`--files-read-mibps`, `--files-read-iops`), on top of theirs | they wait, then 503 |

They are apart from the visitors' own (`files-address.md`), and a project's own limits set by the operator there don't change these. So a flood through the CDN takes nothing from those who come directly. **A
stranger can still use up one project's share** with made-up names, as those are never cached; its files that aren't in the cache then give 503.

**Bytes** sent to a zone, also in downloads that broke off, count against the CDN budget, not the bandwidth. They are written down every 10
seconds; a crash loses that much.

**The cache.** Files keep the `Cache-Control` they have on the files address, and the zone is told besides, with `s-maxage`, to keep its copy
for **at most five minutes** before it asks again. Browsers ignore that. An unchanged file costs a 304, whatever its size. If the owner's own lifetime
is shorter, that one holds; with `no-cache`, `private`, a lifetime of 0 or one that can't be read, neither the zone nor a browser behind it keeps anything. Of the owner's
value only `public`, `immutable`, `must-revalidate`, `no-transform` and the lifetimes are passed on. Errors and refusals are `private, no-store`.

- **Without any purge a deleted file is gone from the CDN after at most ten minutes, twice the limit:** the provider has two layers, and a server that takes its copy
  from the middle one at the end of its time keeps it for five minutes more (measured with a limit of 60 seconds: old answers until 111 seconds after the first fetch). The provider names about a minute for a purge, and guarantees no time.
- So the CDN also carries files through an outage of this server only until their five minutes are over. There is no setting for a longer time.
- Writing or deleting an object purges its address. A deploy that closes anything, or a restore of the project's object store, purges the
  whole zone. **Each purge is sent twice, the second normally one to three minutes later,** for a fetch whose last bytes were on their way at the first.
- A file changed while the CDN fetches it ends that download, so that the old one isn't kept. Visitors who come directly get theirs to the end.
- The second purge of an object is on record before the object changes. If the server crashes in between, the first one is
  missing, and the old file can be served until the second goes out, normally within three minutes of the restart.
- A purge names one spelling of an address. A fetch under another (`/b/%61` for `/b/a`) is answered, but not to be cached.
- While a project's purges can't be recorded (`ALARM: a zone's purges can't be read`), writing its files and deploys that close some
  fail: a deleted file would otherwise stay public unnoticed.

**Tried on a real zone (2026-12-29):** the provider honours `private, no-store`, keeps nothing of a download that broke off, and after `s-maxage` asks again with the
`ETag` and takes a 304, for ranges too (files up to 10 MB). It ignores `CDN-Cache-Control`. Its own cache-time setting must stay off: with it, it kept a page sent as `no-cache`.
When this server fails, visitors get the cached file until its time is over, then an error: ours as it is (404, 500), 502 for a broken connection, 504 after a minute without
an answer. If the connection breaks in the middle of a file that is being fetched, the visitor's download fails too, and is never a short file that looks finished.
**Taken on trust until tried:** that it asks for the path as the visitor sent it.
