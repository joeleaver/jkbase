# Disks

Your app's data disk is where `volumes` live: files that stay across deploys and restarts. You can also have it
copied off the server every night.

```toml
[project]
name = "my-app"

[servers.api]
source = "./api"
port = 3000
volumes = [{ name = "data", mount = "/app/data" }]   # keep what /app/data holds

[volumes]
size = "10GiB"                                       # optional; 1 GiB without it
```

```bash
jkbase deploy
jkbase usage                # what the disk counts against your quota, and what it uses
jkbase backup disk on       # optional: nightly copies off the server (billed, see below)
jkbase backup               # how the copies stand
```

## What stays

- **Stays:** everything in a mounted volume, across deploys, restarts, rollbacks and sleep. A
  [co-located database](databases.md) lives on the same disk.
- **Does not:** anything written elsewhere in the server's file system. It is held in memory and gone at the
  next deploy, restart or fresh boot. Build output isn't kept either: it comes from your source.
- **Shared:** there is one disk per project, however many servers you have. Volumes are folders on it, named by
  their `name`, so two servers that use the same `name` see the same folder. There is no limit per volume.
- Deleting the project deletes the disk.

[Servers](servers.md) says how to declare a volume.

## Size

`[volumes] size` takes the same units as `[database] size`: `GiB`, `MiB`, `GB`, `G` and so on. It needs at
least one server with `volumes`.

- **The smallest disk is 1 GiB**, and that is the default.
- **It counts in full against your storage quota** (16 GiB by default, shared with the rest of the project),
  however little is on it. A deploy whose disk doesn't fit is refused, and your current version keeps running.
- **It grows at the next deploy that raises it.** What is on it stays.
- **It never shrinks.** A smaller `size`, none at all, or a rollback leave it as large as it is. A rollback is
  never refused for size: a disk still to be grown gets the room there is.
- **With a co-located database** that sets `[database] size` too, the disk gets the sum of the two. A
  `dedicated` database has its own disk, sized by `[database] size` alone, and both must fit the quota.
  Without `[volumes] size`, a `[database] size` that doesn't fit is cut to the room there is, not refused.

## Reading usage

`jkbase usage` shows two numbers: what counts against the quota (data disks at full size) and what is in use
and billed (the blocks actually written). Blocks written stay in use after you delete the files.

## Disk backups

A nightly copy of the app's data disk, encrypted and kept at another provider. Off until you turn it on.
Whether your server offers it is the operator's choice; the hosted platform does.

**Turn it on or off** as the project's owner (or the operator), signed in with your own login. A push token or an
object-storage key can't, and nothing in `jkbase.toml` does.

```bash
jkbase backup disk on              # shows the price and the estimated cost, then asks
jkbase backup disk on --yes        # don't ask (the cost is still shown)
jkbase backup disk off
```

In the [console](console.md): the project's **Storage** tab, **Disk backups**.

**What is copied:** the whole disk as it is at one moment, as after a power cut. A co-located database is on it,
at the same moment as your files. SQLite and other databases recover from that; an app that writes files without
care might not. A dedicated database's disk is not copied (its own [database backups](databases.md) are).
Deleted files can stay in copies.

**When:** about once a day, a day after the last copy. It isn't a fixed hour. The first copy is made soon after
you turn them on. A sleeping app is copied without waking it. A running app **pauses twice per copy**, usually
for some milliseconds, never for more than half a second. A failed try is repeated, and `jkbase backup` shows
why it failed. Up to a day's changes can be lost; if copies keep failing, more.

**Check on it** with `jkbase backup` (or the console): the last good copy, whether it has been checked, whether
it is late, what it costs this month.

## Restoring a disk

**The platform operator does it; you can't yet do it yourself.** Ask them. What to expect:

- They stop the server for the restore, so **every project on it is unreachable** meanwhile. Only your
  project's VM is ended.
- The newest good copy is put back (or an older one you choose with them). Your app then boots fresh, as after a
  power cut at the time of the copy. Anything written after it is gone from the disk.
- The disk being replaced is set aside on the server.
- A co-located database comes back with the disk. Restoring one of its own [backups](databases.md) afterwards
  replaces what the disk holds.

[restore-control.md](../restore-control.md) is the operator's runbook.

## How long copies are kept

Each copy is kept at least 30 days; while backups are on, the last good one is kept longer if nothing newer
replaces it. Turn them off, or delete the project, and the copies are deleted about 30 days later, **the last
good one too**.

## Price and limits

| | |
|---|---|
| Disk size | 1 GiB or more, within your storage quota |
| Disk backups | $0.30 per GB in use per month (1 GB = 10^9 bytes), prorated |
| What "in use" is | every block ever written to the disk, deleted files' included |
| Billed from | the first copy; a night without a copy isn't billed |
| Price changes | backups that are on keep the price you agreed to |
| Largest disk that can be backed up | about 27 GB in use |

So 10 GB in use costs about $3.00 a month. A disk over the limit is not copied; `jkbase backup` says so.

## What isn't there

- No restoring a disk yourself, no download of a copy.
- No copies more often than daily, and none of a disk you didn't turn on.
- No shrinking a disk, no per-volume size limit, no volumes for static sites or functions.

See [Backups](backups.md) for everything else that is, or isn't, copied.
