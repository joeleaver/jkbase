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
- **C, at two looks 20 minutes apart,** with 8 wakes or more in the hour: the median wake over 5 s and twice the usual; or more than
  a quarter of them over 20 s, and twice the usual share.
- **D:** a listed site that answered at the start doesn't within 120 s, and again 5 minutes later. Looked at every 2 hours. `502`, `503`
  and `504` are no answer.

"The usual" is the baseline, recorded from hours before backups were on. A restart by `systemctl` isn't "by itself": the watcher takes
the new state, forgets what was before, gives the API 10 minutes, and carries on.

## The alarm

While all is well it pings one address (healthchecks.io or the like) every 10 minutes. After a stop, or when it can't judge, it stops.
**Silence is the alarm**: give the check there a period of 10 minutes and a grace of 20 to 30. Pings that fail never lead to a stop.

It also goes silent, without a stop, over a line that looks like a panic's but can't be shown to be the server's: `status` says
`DOUBT`. Look at the journal, then arm again.

## Install it

```bash
sudo tools/install-backup-watch.sh            # starts nothing, arms nothing; --check: is it installed?
sudo install -m 0600 /dev/null /etc/jkbase-backup-watch/alarm-url
sudoedit /etc/jkbase-backup-watch/alarm-url   # the ping address, one line; never as an argument
sudoedit /etc/jkbase-backup-watch/sites       # host names to visit, one a line
```

List only sites whose owners you trust: an owner who makes a listed site fail causes a stop. Each visit wakes the app.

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

`arm` refuses whatever would make a switch-off refuse later. It outlasts reboots. Changed `alarm-url` or `sites`: arm again.

## What the switch-off does

1. Takes the lock deploys hold (below), and does nothing if backups are off in the running server.
2. Refuses, changing nothing, if the drop-in holds more, the setting is made elsewhere too, or **the program on disk isn't the
   one that runs**: a failed deploy may have left a build nobody judged.
3. Sets the latch. From here on it happens once, whatever comes.
4. Waits up to 5 minutes for running builds, not for rule A. Not longer, or a tenant could keep the harm going by building.
5. Moves the drop-in to `/var/lib/jkbase-backup-off/95-backups.conf.<arming>`, reloads systemd, and restarts the server with `.upgrading`.
6. Waits for the API, and looks in the new process that backups are off.

`status` then says `done`, `refused` or `failed`; the watcher ends, and the alarm rings by its silence. Killed halfway or cut off by a
reboot, it goes on where it was, and doesn't restart the server twice.

**Afterwards:** find out why. To go on, move the drop-in back, `systemctl daemon-reload`, restart as a deploy does, and arm again.
Only `arm` makes another switch-off possible.

## Keeping apart from a deploy

`tools/deploy-server.sh` holds `/run/jkbase-restart.lock` (`tools/restart-lock.sh`) from before its build until the API answers; the
switch-off holds it from its last look until the end. The second one waits. A deploy waits 25 minutes at most, then stops
before it has changed anything. A switch-off that had to wait does nothing: the watcher judges the new server and asks again if it must. So a stop
during a deploy comes only after it. A fresh `.upgrading` without the lock (another script) is waited for in the same way.

**Restarting by hand:** disarm first, or hold the lock: `sudo flock /run/jkbase-restart.lock systemctl restart jkbase`.

## What can go wrong on purpose

**A tenant** can put any text in the server's log. Only lines of the server's own process count, in its exact form, with known messages; of
those only the project's id is used, as a key. The server writes one event as one line (`log_lines.rs`), so no text begins a line. **Under a
server from before that**, text with a line break and the right colours in it could be taken for a line of the server's. A panic is believed
only with the id of a living thread of the server.
A tenant can still *behave* so that rules B to D see it: an app that never starts makes failed wakes. That costs one switch-off, never more.

**Whoever takes over the watcher's user** can:
- cause one switch-off per arming, with one restart, and the builds running then lost. The request holds one of seven words, or is thrown away;
- keep quiet: ask for nothing, and go on pinging;
- read the journal, and the lists of sites and the alarm's address.

It can't write anything else, hold up a deploy (the lock is root's), see `/var/jkbase`, or reach other addresses than
this machine's, the alarm's and the DNS server's. `arm` looks those up; if the alarm's change, the pings fail: arm again.

## Tests

`tools/backup-watch/watch.test.py`, `tools/backup-watch/off.test.py` and `tools/install-backup-watch.test.sh`: made-up servers, no root.
**Try the switch-off once** on a test host (never production) with backups on: `baseline`, `arm`, then

```bash
echo slow | sudo -u jkbase-backup-watch tee /var/lib/jkbase-backup-watch/request
journalctl -fu jkbase-backup-off
sudo jkbase-backup-watch status     # done; backups off; the apps never stopped
```
