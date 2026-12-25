# The backup watcher: stopping a first round that does harm

The first round of off-server backups reads everything there is, for hours or days, on the disks tenants use. This watches
the platform meanwhile, on the machine itself, and **switches only the backups off** if the round harms it. Same
program, same data; the apps' VMs are taken over as in a deploy. It is for that round, and ends when disarmed.

| Part | Runs as | Does |
|---|---|---|
| `jkbase-backup-watch.service` (`tools/backup-watch/watch.py`) | its own user, which may read the journal | judges, pings the alarm, asks |
| `jkbase-backup-off.path` | | starts the next one when asked |
| `jkbase-backup-off.service` (`off.py`) | root, a oneshot | the switch-off, once per arming |
| `jkbase-backup-watch` (`ctl.py`) | a person, with sudo | `baseline`, `arm`, `disarm`, `status` |

## When it stops the backups

- **A, at once:** the API misses 3 probes a minute apart, the server restarted by itself, or it panicked.
- **B, in the last hour:** 4 failed wakes or more and over 3 times the usual; or 3 forced stops at sleep or more and over 3 times the usual.
  One project counts for two at most, so a single broken app is never enough, and two are.
- **C, at two looks 20 minutes apart,** with 8 wakes or more in the hour: the median wake over 5 s and twice the usual; or more than
  a quarter of them over 20 s, and twice the usual share. A wake is measured from the visit's first attempt, also when the client gave
  up and asked again within 45 s. One that failed counts for B, not here.
- **D:** a listed site that answered at the start doesn't within 120 s, and again 5 minutes later. Looked at every 2 hours. `502`, `503`
  and `504` are no answer.

"The usual" is the baseline, recorded from hours before backups were on. A restart by `systemctl` isn't "by itself": the watcher takes
the new state, forgets what was before, gives the API 10 minutes, and carries on.

## The alarm

While all is well it pings one address (healthchecks.io or the like) every 10 minutes. After a stop, or when it can't judge, it stops.
**Silence is the alarm**: give the check there a period of 10 minutes and a grace of 20 to 30. Pings that fail never lead to a stop.

No pings either when it is blind: no sign of life from the server in the journal for 15 minutes (the server logs `still logging`
every 5; a stuck reader, dropped lines or another log level all end that), its `journalctl` doesn't stay up (it is started
again every 10 seconds, and goes on where it was), or no listed site answered yet, so that rule D has nothing to go by.

It also goes silent, without a stop, over a line that looks like a panic's but can't be shown to be the server's: `status` says
`DOUBT`. Look at the journal, then disarm and arm.

## Install it

```bash
sudo tools/install-backup-watch.sh            # starts nothing, arms nothing; --check: is it installed?
sudo install -m 0600 /dev/null /etc/jkbase-backup-watch/alarm-url
sudoedit /etc/jkbase-backup-watch/alarm-url   # the ping address, one line; never as an argument
sudoedit /etc/jkbase-backup-watch/sites       # host names to visit, one a line
```

List only sites whose owners you trust: an owner who makes a listed site fail causes a stop. Each visit wakes the app.

`sudo tools/install-backup-watch.sh --uninstall` takes it away again, and ends whatever still runs as the watcher's user. It
refuses while armed or while a switch-off is at work, and leaves `/etc/jkbase-backup-watch` and a drop-in that was moved.

**Not with the slow tier.** With `JKBASE_SLOW_TIER_CONFIG` (or `--slow-tier-config`) set, the backup setting also holds the keys to the objects
moved there ([cold-storage-tier-design.md](cold-storage-tier-design.md)); without it each read of one answers 500. So `arm` refuses, and so does a
switch-off if the slow tier was configured later. The pings then stop, and a person must act.

The backup setting must be alone in `/etc/systemd/system/jkbase.service.d/95-backups.conf`: `[Service]`, one
`Environment=JKBASE_BACKUP_CONFIG=…`, comments. The switch-off moves that file, so it refuses one that holds more.

## Arm it

```bash
sudo jkbase-backup-watch baseline "2026-01-01 08:00" "2026-01-01 14:00"   # UTC, before backups were on; 1 to 48 h
# ... switch the backups on, then:
sudo jkbase-backup-watch arm
sudo jkbase-backup-watch status
sudo jkbase-backup-watch disarm      # when the round is over
```

`arm` doesn't check that a ping arrives: wait until `status` shows a `last ping`, and look at the check itself. One that was never pinged may never ring.

`arm` refuses whatever would make a switch-off refuse later. A deploy may change that: `status` looks again, and says `WOULD REFUSE` and
why. The arming outlasts reboots.

It also refuses while armed: **`disarm` first**, also after a change of `alarm-url` or `sites`. In between nothing watches and the pings stop, so
an `arm` that then refuses, or is forgotten, rings the alarm.

It starts the watcher with the latch at `arming`, in which nothing can be asked for or switched off, and waits, a minute or so, until the running watcher says that its `journalctl` stays up and that it read a sign of life of the last 15
minutes: only that shows that its sandbox lets it read. That line may be from before the arming, so it doesn't show that new ones arrive; if
they don't, the pings stop within 15 minutes. `armed` is the last step; a harm seen while it waited is asked about then, within a minute or so.

So an `arm` that fails or is cut off has armed nothing, wherever that was. It clears away what it began, or says what is left; killed outright, it
leaves the latch at `arming` and maybe the units running, which do nothing: no request, no ping. `arm` again, or `disarm`.

`disarm` is the only way to take back a switch-off that was asked for and hasn't begun. It ends an `arm` at work too. One that has begun goes on.
On a full disk it removes the latch instead of writing it.

## What the switch-off does

1. Takes the lock deploys hold (below), and does nothing if backups are off in the running server.
2. Refuses, changing nothing, if the slow tier is configured, the drop-in holds more, the setting is made elsewhere too, or **the
   program on disk isn't the one that runs**: a failed deploy may have left a build nobody judged.
3. Sets the latch. From here on it happens once, whatever comes.
4. Waits up to 5 minutes for running builds, not for rule A. Not longer, or a tenant could keep the harm going by building.
5. Moves the drop-in to `/var/lib/jkbase-backup-off/95-backups.conf.<arming>`, reloads systemd, looks at all of 2 again, and
   restarts the server with `.upgrading`. If it refuses now, or systemd doesn't reload in 3 tries, the drop-in goes back.
6. Waits for the API, and looks in the new process that backups are off.

`status` then says `done`, `refused` or `failed`; the watcher ends, and the alarm rings by its silence. Killed halfway or cut off by a
reboot, it goes on where it was, and doesn't restart the server twice.

**Afterwards:** find out why. To go on, move the drop-in back, `systemctl daemon-reload`, restart as a deploy does, and arm again.
Only `arm` makes another switch-off possible.

## Keeping apart from a deploy

`tools/deploy-server.sh` holds `/run/jkbase-restart.lock` (`tools/restart-lock.sh`) from before its build until the API answers; the
switch-off holds it from its last look until the end. The second one waits. A deploy waits 35 minutes at most, then stops
before it has changed anything. A fresh `.upgrading` without the lock (another script) is waited for like a deploy.

So a stop asked for during a deploy comes only after it. What becomes of it then:

| Meanwhile | The request |
|---|---|
| the deploy restarted the server, or somebody did | is put aside; the watcher judges the new server, and asks again if that one does harm too (rule A within minutes, B and C from what happens from then on) |
| somebody stopped the server | is put aside: nothing starts it again |
| the deploy died, or failed before its restart | stands, and goes ahead now; or is refused if the deploy left another build |
| the server crashed and systemd started it | stands: that is no reason to forget the harm |
| the lock isn't free after 2 hours | stands, and the wait begins again. The alarm has been ringing since the request: a person must look at the deploy |

"Restarted by somebody" is read from systemd: another `InvocationID`, and `NRestarts` 0.

**Restarting by hand:** disarm first, or hold the lock: `sudo flock /run/jkbase-restart.lock systemctl restart jkbase`.

## What can go wrong on purpose

**A tenant** can put any text in the server's log. Only lines of the server's own process count, in its exact form, with known messages; of
those only the project's id is used, as a key. The server writes one event as one line (`log_lines.rs`), so no text begins a line. A server
from before that gives no sign of life either, so under one `arm` refuses. A panic is believed
only with the id of a living thread of the server.
A tenant can still *behave* so that rules B to D see it: two projects whose apps never start make enough failed wakes. That costs one switch-off, never more.

**Whoever takes over the watcher's user** can:
- cause one switch-off per arming, with one restart, and the builds running then lost. The request holds one of seven words, or is thrown away;
- keep quiet: ask for nothing, and go on pinging;
- read the journal, and the lists of sites and the alarm's address.

It can't write anything else, hold up a deploy (the lock is root's), see `/var/jkbase`, or reach other addresses than
this machine's, the alarm's and the DNS server's. `arm` looks those up; if the alarm's change, the pings fail: disarm and arm.

## Tests

`tools/backup-watch/` `rule.test.py`, `watch.test.py`, `off.test.py` and `ctl.test.py`, and `tools/install-backup-watch.test.sh`: made-up servers, no root.
Its `--systemd` (root, a throwaway machine such as CI's only) installs and arms the real units, so that the watcher reads the real journal.

**Try the switch-off once** on a test host (never production) with backups on: `baseline`, `arm`, then

```bash
echo slow | sudo -u jkbase-backup-watch tee /var/lib/jkbase-backup-watch/request
journalctl -fu jkbase-backup-off
sudo jkbase-backup-watch status     # done; backups off; the apps never stopped
```
