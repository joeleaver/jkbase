# Operating the CDN

The design is in `static-edge-cdn-design.md`, "The CDN" to "Paying for CDN traffic". This is how to run it. The
code: `crates/jkbase-cdn` (the provider), `crates/jkbase-control/src/cdn` (zones and budgets),
`crates/jkbase-server/src/boot/cdn.rs` (start), `tools/cdn-zones.py` (the operator's part).

**Not in service yet.** The files address is built apart from this. Until it is joined up
(`FilesAddress` in `cdn/seam.rs`), a zone can be taken and gets its cap and settings, but no hostname, so no
visitor is ever sent to it.

## What protects what

| | |
|---|---|
| Other projects in the provider account | The server's key opens the pool's zones and nothing else, and can't create or delete. The server acts only on zone ids entered in its own records |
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
   63 seconds after the last byte, which is no promise. At 10 Gbit/s two minutes are 150 GB, $1.50 to $9.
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
and a failed top-up. **A balance below zero stops every zone in the account, other projects' included.**

In the server's log, all starting with `cdn:`:

| Text | Do |
|---|---|
| `ALARM: usage can't be read` | For 15 minutes or more, only the caps have held. Check the provider's status and the key |
| `the zone pool runs low` | Make zones, a new key, and enter them |
| `ALARM: the provider stopped a zone that is below its cap` | Usually the balance. The owner sees "stopped by the provider". When it is back its cache is emptied |
| `stopped the zone at its monthly cap, though by our figures` | The figures are behind. Raise the budget, or let it be |
| `a zone had no limit at all` | It was set again. Find out who removed it |
| `a zone isn't as we set it` | It was set again. If it comes back, compare the provider's settings with `bunny/settings.rs` |
| `zones are in use and no --cdn-key-file is given` | Put the key back, or finish "Going back" |
| `PROJECT DELETE CLEANUP FAILED` naming `cdn zone` | Normal for some ten minutes after a delete, see below |

## Renewing the key, adding zones

A key can't be changed and expires, so both are one job: `make` if zones are needed, `key` with a new file name,
replace the file on the server, restart, `zones --add` the new ids. Then delete the old key in the provider's
dashboard. The old key works until then, so nothing is interrupted. The server's key file is read at start only.

If the key expires, zones go on serving within their caps, but budgets, purges and deletes wait. A deleted or
changed file may then still be served from the cache: renew in time.

## Deleting a project

Its zone refuses everything at once. DNS is pointed away, and after ten minutes, when no resolver has the old answer,
the hostname comes off; the zone is emptied, gets new secrets and the lowest cap, and is parked. Until then the
project's name can't be registered again. `jkbase cdn zones` lists parked zones: delete those at the provider when
convenient, never earlier. A hostname taken off while DNS still names the zone could be claimed by another
customer of the provider.

## Going back

- One project: `jkbase cdn off`. Files come from jkbase again and count against its bandwidth. The zone stays the project's.
- Everything: switch each project off, wait until `jkbase cdn` says off for all, then remove both settings and restart.
  Don't remove them first: nobody would then watch the zones, and only their caps would hold.
- An older server version ignores the CDN's records, and so has the same effect as removing the settings.
- Emergency, a zone must stop now: `jkbase cdn budget --project NAME --set 0` blocks it.
- Stolen server key: delete it in the provider's dashboard first. It can raise caps and change the pool's zones, but
  touch no other. Then make a new one, install it and restart; differences are put right at the first look.
