# Operating the CDN

The design is in `static-edge-cdn-design.md`, "The CDN" to "Paying for CDN traffic". This is how to run it. The
code: `crates/jkbase-cdn` (the provider), `crates/jkbase-control/src/cdn` (zones and budgets),
`crates/jkbase-server/src/boot/cdn.rs` (start), `tools/cdn-zones.py` (the operator's part).

**Not in service yet.** The files address is built apart from this. Until it is joined up
(`FilesAddress` in `cdn/seam.rs`), a zone can be taken and gets its cap and settings, but no hostname, so no
visitor is ever sent to it. What joining up takes is at the end.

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

**To decide before a customer gets a budget:** whether the amounts above are acceptable. What bounds the loss for sure
is the account's balance: keep it, and the automatic top-up, at an amount you can afford to lose.

## Setting up

All with the account's own key, on the operator's machine, never on the server. Put it in a file only you can read
(`chmod 600`). Each command changes nothing until you add `--apply`.

1. Create zones. Each gets its cap in the call that creates it.
   ```bash
   tools/cdn-zones.py --account-key-file KEYFILE make --count 10 --origin-host ORIGIN --apply
   ```
   `ORIGIN` is a name that leads straight to the server, never one that is itself served through the CDN.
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
   Without them nothing of the CDN runs. With only one, or a key file that others can read, the server
   refuses to start.
4. After the restart, enter the zones. The server reads each first and refuses one that has no cap or is in use.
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
- For scale: a game of 2.1 GB is 1 TB for about 475 installs.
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

It reports few free zones, a zone without a cap, a key about to expire or older than the newest zones, a low balance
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
| `ALARM: a zone's row can't be read` | Nobody watches that zone; the others go on. Until it is repaired no project gets a zone and no deleted project's name is free again. Stop it in the dashboard, then restore or repair the record. `jkbase cdn zones` shows it as `damaged` |
| `ALARM: a zone's purges can't be read` | Deleted files may still be served from it: purge the whole zone in the dashboard |
| `ALARM: our records call a zone free that isn't` | It is parked. "After restoring the control store", step 3 |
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
the hostname comes off; the zone is emptied, gets new secrets and the lowest cap, and is parked. Until then the
project's name can't be registered again; whoever deletes it is told so, with the time. This wait is planned and logged as
information, not as a failure. A restart begins the ten minutes anew. A hostname taken off while DNS still names the zone
could be claimed by another customer of the provider.

`jkbase cdn zones` lists parked zones. Delete those at the provider when convenient, never earlier, and then take them off the
operator's record, or no new key can be made:

```bash
tools/cdn-zones.py --account-key-file KEYFILE forget --zone ID --apply
```

It forgets only zones on the record that the provider says are gone.

A zone whose first check failed was never ours to change: the server writes nothing to it, and parks it if its project is
deleted. Look what it is before deleting it.

## After restoring the control store

A copy doesn't know what happened after it was made. A zone given to a project since then reads as free, while it may be
serving, and **nobody meters it**; only its last cap holds. A zone that was free in the copy and is given out again would be
another project's. The server guards against both: at its first look after a start, and every hour, it reads each zone it
calls free, and parks and reports any that isn't unused. It changes nothing at the provider, as it can't know whose the zone is.
So, **before the server runs with the key again**:

1. Start it with both CDN settings removed, and list what it knows: `jkbase cdn zones`.
2. Compare that with the operator's record (`~/.config/jkbase/cdn-zones.json`). In the provider's dashboard, look at every
   zone on the record that the server lists as free or not at all. One with a hostname or rules is in use.
3. Stop each of those: switch on its block rule, and set its cap to 1 byte. Never 0, which is no limit. Note its usage this
   month: the restored records lack it, and its project's budget doesn't count it.
4. Put the settings back and restart. Enter what is missing with `zones --add`; it refuses those in use.
5. For a project that had one of them, take its files address off that zone in DNS, wait ten minutes, then remove the hostname
   there. Then switch its CDN on again; it gets another zone. Lower its budget by what the old zone used. Delete the old
   zone and `forget` it.
6. Budgets, and which zones were switched off, are also as old as the copy: go through `jkbase cdn --project NAME` for each.
   Purges asked for since then and not done are lost: when in doubt, switch the project's CDN off and on, which empties the cache.

## Going back

- One project: `jkbase cdn off`. Files come from jkbase again and count against its bandwidth. The zone stays the project's.
- Everything: switch each project off, wait until `jkbase cdn` says off for all, then remove both settings and restart.
  Don't remove them first: nobody would then watch the zones, and only their caps would hold.
- An older server version ignores the CDN's records, and so has the same effect as removing the settings. **It also makes no
  backups of the control store:** its snapshots refuse tables they don't know, and the CDN's stay in the store once this
  version has run. That can't be changed in versions already released. So go back only for as long as it takes, and copy the
  store by hand with the server stopped. From this version on, a snapshot copies unknown tables whole, so going back to it from
  a later one keeps the backups.
- Emergency, a zone must stop now: `jkbase cdn budget --project NAME --set 0`. It blocks the zone and sets the cap to 1 byte,
  each tried even if the other fails; either stops the zone. If one failed, the command says what holds. If neither
  did, or the server is down, do it in the provider's dashboard.
- Stolen server key: delete it in the provider's dashboard first. It can raise caps and change the pool's zones, but
  touch no other. Then make a new one, install it and restart; differences are put right at the first look.

## Joining up the files address

What is left to do when it exists:

- Implement `FilesAddress` (`cdn/seam.rs`) and give it to `Cdn` at start in place of `NoFilesAddress`.
- Ask `Cdn` who a fetch from the CDN is for (`OriginZone`), and count its bytes under the zone.
- **Read the origin secret before it is stripped.** `proxy_request` (`jkbase-proxy/src/lib.rs`) takes the header
  `x-jkbase-cdn-origin` off every request first of all, so that no VM, static site or WebSocket ever sees one. The files address must
  look at it before that line, only for the host that is `--cdn-origin-host`, and pass on the project it stands for,
  never the header.
- On that host, refuse a request without a valid secret.
