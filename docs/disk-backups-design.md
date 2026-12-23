# Disk backups: a nightly off-server copy of an app's data disk

Status: **design, with a measured prototype** (2026-12-22). No product code yet. This is step 4 of the
[slow-tier design's order of work](cold-storage-tier-design.md#order-of-work) and step 3 of
[storage-scale-out-design.md](storage-scale-out-design.md). Everything after "a file is ready to seal" (sealing, copy records,
locks, the keeper, retire notes) is that first document's and isn't repeated here.

## In short

- Every data disk gets a thin **device-mapper layer** above its loop device. For a copy we pause the VM, push its written data down,
  put a **dm-snapshot** in place, and resume. The frozen view is then read slowly while the app runs on.
- **Measured freeze: 6 to 7 ms at the median, 81 ms at worst**, on a busy development machine. **Not measured on production's hard disks.**
- Every copy taken this way (45 checked) passed `fsck` and opened in SQLite with every transaction confirmed before the pause.
- **The guest isn't needed.** Its flush only adds data the app never asked to have made safe.
- **Running VMs move onto the new layer without a restart**, by a pause of 2 to 10 ms.
- **Whole disk every night, not changed blocks.** It costs about $0.14 a month per GB in use.
- **The first version of backups needs no format change.** There are two rules for its keeper to [confirm](#what-the-first-version-needs-now).

## What the disks are today

`LocalLoop` binds `{id}.img`, a sparse ext4 file, to `/dev/loopN`, and Firecracker opens that device as drive `data`. Three facts shape the design:

- **Written data waits in the host's memory.** Firecracker's default block engine writes through the page cache of the device it opened. A snapshot
  below that cache misses confirmed data, and what it has isn't in order. So the VM must be paused and that cache pushed down first. The
  [negative control](#what-was-measured) shows the loss.
- **A guest's `fsync` never reaches the disk.** We set no `cache_type`, so Firecracker uses `Unsafe` and offers no flush: the guest sees
  `write_cache = write through`. A killed Firecracker loses nothing, but a **host power cut can lose transactions an app
  was told are safe**. That is so today, with or without backups. It is [the owner's decision](#decisions-for-the-owner) and a separate change.
- **Images never shrink.** Firecracker offers no discard (`discard_max_bytes = 0`), so a block once written stays allocated.

## The approach

```
Firecracker ── /dev/mapper/jkbdisk-<id> ── linear ─────────────── /dev/loopN ── <id>.img     (normally)

Firecracker ── /dev/mapper/jkbdisk-<id> ── snapshot-origin ────┬─ /dev/loopN ── <id>.img     (during a copy)
copier ─────── /dev/mapper/jkbdisk-<id>-snap ── snapshot (RO) ─┴─ /dev/loopM ── <id>.cow
```

While a copy runs, the first write to each chunk copies the old contents to the snapshot area, so the copier sees the disk as it was. **The live
disk always holds the live data.** Nothing has to be merged back, and dropping the snapshot at any moment is safe.

### Taking a copy

1. **Prepare, app running.** Check free space, preallocate the snapshot area, bind its loop, create the snapshot device and load both new
   tables as inactive. All that is slow or can fail happens here.
2. **Ask the agent to sync** (`/_jkbase/sync`), for at most 3 s. No answer, or a lie: go on.
3. **Push the device's cache down** once with the app running (`sync_file_range` on the dm device). If this takes over 200 ms the host is
   too busy, so give up and try later.
4. **Pause** the VM, push down again, **suspend** the dm device, activate the snapshot, resume the dm device, **resume** the VM. The dm steps
   are three ioctls, no processes started.
5. **Read** the snapshot with `O_DIRECT`, compress, and seal to a temp file. Drop the snapshot. **Only then upload**, so the snapshot
   lives for the reading, never for the network.

- **Pushing down is not a disk flush.** It ends in the image file's page cache, so the freeze doesn't wait for the platters unless the kernel is throttling
  writers. Step 3 tests for that. An `fsync` here would tie the freeze to the hard disks.
- **The freeze has a budget of 500 ms.** If the pause and the push-down use 250 ms, the VM is resumed, the snapshot dropped, and the copy retried an hour later.
  The suspend can't be cut short, but by then the VM is paused and its cache clean, so nothing is in flight.
- **Holes are skipped** by walking the image with `SEEK_DATA` after the freeze. That is safe because nothing punches holes: a hole
  seen later was a hole at the freeze. If discard is ever offered to guests, the walk must move inside the freeze. The walk reads the host's own file map, not the guest's filesystem.
- **Reading has a rate cap, 30 MB/s to start with.** The I/O priority of the copier's thread probably doesn't help: the loop driver's workers do the disk I/O. The
  cap works whatever the scheduler does. 8 GB takes about 4.5 minutes.

### The limits on a hostile guest

| It tries to | What stops it |
|---|---|
| Lie about, stall or refuse the sync | Nothing depends on it. 3 s deadline |
| Write flat out to fill the snapshot area | The area is preallocated: the disk's size plus 2%, at most 2 GiB. A disk up to about 2 GB can't overflow it. A bigger one that does loses **its copy**; its app runs on. Backoff as for any failed copy |
| Fill the server | One snapshot at a time on the whole server. No copy starts unless the area and the sealed file fit with 20% of the server's disk still free |
| Slow the server with copy-on-write | At most 2 GiB of extra reads and writes, once a night |
| Hold up other owners' copies | A disk copy uses its owner's turn in the existing rota ([copy turns](cold-storage-tier-design.md#the-life-of-a-copy)), one disk a turn, and an owner that overruns sits out turns. Reading ends after 15 minutes at the latest |
| Attack the host through the disk's contents | The host treats it as bytes: never mounts it, never runs `fsck` or `debugfs` on it. Only the keeper's throwaway microVM opens it |
| Fill the bucket | One copy a night and one on demand per tenant per day, as for databases |

The reading step can't be split between turns, as the frozen view would have to stay. So `L` in that document's delay bounds becomes at least 4.5 minutes when somebody has 8 GB in use.

### Fencing stays true

- The dm device is opened for writing only by the Firecracker the holder record names. The snapshot device is read-only.
- `attach_rwo` keeps its gate (live holder: refuse), then builds loop, dm layer and holder record in that order.
- `adopt_writer` today proves that Firecracker has `/dev/loopN` open. It must prove instead that Firecracker has the dm device open (by device number), that its table is
  exactly `linear` or `snapshot-origin` over the recorded loop, and that the loop backs this image. A doubt refuses, as now.
- **The rule that keeps copies true: while a snapshot lives, every write goes through that dm device.** Today's attach "defensively" binds a second loop
  to the image. During a copy that would let writes pass by the snapshot and spoil it, so attach reuses the dm stack if a copy is running.
- `detach` leaves the stack up while a copy reads it, and the end of the copy takes it down. `destroy`, growing the disk, a restore, or an attach
  that finds anything unexpected **cancels the copy**: swap the snapshot's table for `error`, the reader gets `EIO`, remove. That took 53 ms. No app waits for a copy.

### Racing with hibernate, wake, deploy and delete

The freeze must not hold the platform lock, or one slow disk would stall every wake. It takes a lock for that VM alone, notes the VM incarnation, and uses its own
connection to the Firecracker socket. Hibernate, stop, deploy and delete take the same lock, so they wait for one freeze (500 ms at most) and never for a copy.

### Apps that are asleep

**Hibernation doesn't flush the guest.** `hibernate_project` ships logs, pauses and snapshots memory. The deploy path does call `sync_agent`. So a sleeping app's newest unsynced
writes are only in its memory snapshot, and its disk alone is like one after a power cut: everything the app had confirmed with `fsync` is there.

- **Add a sync before hibernating**, for at most 3 s. It makes sleeping copies more complete, and protects data when a memory snapshot is unusable and the app cold-boots.
- A sleeping disk needs no pause: build the stack, activate the snapshot, copy. If the app wakes meanwhile, it attaches to the same stack. Tested the other
  way round too: an app that hibernated and woke in mid-copy kept running, and the copy stayed as it was at the freeze.
- Copying only sleeping apps isn't enough. A busy app may never sleep, and it has the most to lose.
- An app whose disk hasn't been attached since its last good copy gets a new record naming the same file, with nothing uploaded.

### Moving running VMs over

At its first start the new server adopts VMs whose Firecracker holds `/dev/loopN` directly. For each: create the dm device over that same loop, sync, pause, push down **the
loop's** cache (each device has its own, and the new one would not see what is in the old), `PATCH /drives/data` to the dm device, resume, rewrite the handoff
record. Tested six times on a live VM with a busy writer. If the swap fails, resume; the app goes on without disk backups until it next stops.

Sleeping apps need nothing: a restore already repoints `data` before it resumes. **Rolling back** to an older server works but isn't seamless: it won't recognise the dm
device, so it stops those VMs and cold-boots them.

## If something crashes

| When | What happens |
|---|---|
| Host crash or power cut | All dm and loop devices are gone. The image is the live disk, as today. At boot, leftover `.cow` files and temp files are deleted. The snapshot isn't persistent, so nothing can bring an old one back |
| Server killed while the copy is being read | The VM runs on. The next server loads `linear` again, drops the snapshot and deletes its area. The copy starts again at a later turn |
| **Server killed between pause and resume** | The worst case: a paused VM on a suspended device. A small marker file is written before the pause. The next server **first resumes every suspended `jkbdisk-*` device**, then resumes marked VMs, then adopts as usual. The app is frozen until then. In the test the recovery calls took 1.2 ms |
| Server hangs in between | The freeze runs on its own thread with a guard that always resumes, and a second thread that resumes the device and the VM after 1 s |
| Snapshot area full or failing | The kernel marks the snapshot invalid, the reader gets `EIO`, the copy fails. Tested: the app ran on and its disk was intact |
| The copy can't be sealed, uploaded or recorded | Snapshot dropped, retried with backoff, reported after two days as for any item |

**The first rule matters even for stopping an app.** `SIGKILL` on a Firecracker whose disk was suspended **hung** until the device was resumed. Recovery
must therefore come before adoption, reaping and cold boots. Hibernation already removes the handoff record before it pauses, so its paused VMs carry no marker and are never resumed by mistake.
A planned restart waits for a freeze in progress. It doesn't wait for a copy.

## What was measured

On the development machine: kernel 7.0, NVMe, Firecracker 1.15.1, and other work running (load 40 to 170 on 32 threads). The guest had 2 vCPUs and 256 MB. One thread committed SQLite
transactions (WAL, `synchronous=FULL`) without a break and reported each over vsock **after** the commit. Another wrote random 64 KB blocks. Before each pause, the host
noted the last transaction reported.

| Run | Freezes | Median | Worst | Longest silence seen from outside: median / worst |
|---|---|---|---|---|
| NVMe, 40 MB/s of other writes | 60 | 6.4 ms | 15.5 ms | 9 / 26 ms |
| The same, without pushing the cache down first | 40 | 10.5 ms | 27 ms | 14 / 28 ms |
| Image on a disk with 8 ms added to every request, 20 MB/s | 45 | 7.4 ms | 23 ms | 12 / 61 ms |
| 24 more, NVMe, half without the guest's sync | 24 | – | 81 ms | – |

With so few samples the 99th percentile is the worst value. The 81 ms came while two tests shared the machine.

- **Copies intact: 45 of 45** (12 + 9 + 24). Each had its journal replayed, then `e2fsck -fn` found nothing, SQLite's `integrity_check` passed, the
  rows matched the counter in the same database, and the last confirmed transaction was there. One copy in an earlier run failed. Two test scripts were writing to the same output file at the
  time. With separate files it didn't happen again.
- **The check can fail.** Without pausing or pushing down, 3 of 3 copies were missing confirmed transactions, or had no usable database.
- **Writes during a copy, NVMe:** no clear change. About 570 to 700 commits a second both ways, 99th percentile 1.7 to 3.2 ms with a copy and 2.2 to 3.0 ms without.
- **Writes during a copy, 8 ms disk:** rate and 99th percentile unchanged, but **single commits stalled**: at worst 38 to 1,625 ms with a copy, 3 to 17 ms
  without. Chunks of 4, 16 and 64 KB all did it, so chunk size stays open. We start with 64 KB, as it means fewer seeks.
- **Live swap from loop to dm:** 2.4 to 10.3 ms, 6 of 6, with the live disk and a copy taken afterwards both intact.

**What this can't say.** The 8 ms delay has no queue, and a real hard disk serves one request at a time, so production will be worse. How much is unknown. The freeze should hold up, because it
doesn't wait for the disk. The stalls are the risk. PR 3 measures both on production's disks with a throwaway VM before any tenant's disk is copied, and tunes the read cap and chunk size.

## The alternatives

| | For | Against |
|---|---|---|
| Pause for the whole copy | Simplest, no new layer | 1.6 s for 258 MB on NVMe. At 100 MB/s, 1 GB is 10 s and 8 GB is 80 s. Fine as a manual stopgap, too long every night |
| Images on a reflink filesystem (XFS, btrfs) | Instant, no copy-on-write area, simplest code | Production is ext4, so it means moving every image to a new volume, with the apps stopped. Live images then fragment, which hurts on hard disks. It still needs the pause and push-down. **The better choice for a new server**, behind the same interface. Not measured |
| `PATCH /drives` onto an overlay for each copy | No permanent layer | The live writes then sit in the overlay: if it fills, **the app** gets I/O errors, and they must be merged back. Used here only for the one move |
| Agent streams files | Small copies, no free blocks | A file set isn't one moment in time, so a busy database can tear. The guest must cooperate, a new parser is exposed to it, and sleeping apps would have to be woken |
| Copy only while asleep | No freeze | A busy app is never copied. Used when it happens to be asleep |
| LVM thin volumes | Snapshots built in | Needs free space for a pool and a move of every disk. A full pool stops every tenant |

## Whole disk, not changed blocks

A copy is **one file: the raw image, compressed, then sealed**. Holes and zeros compress to almost nothing. "In use" is what the image has allocated, before compression.

| | In use | 31 nightly copies | Weekly checks | A month |
|---|---|---|---|---|
| Per GB | 1 GB | $0.126 | $0.018 | **$0.14** |
| A dozen small apps, together | about 1.7 GB | $0.21 | $0.03 | **$0.24** |
| One full 8 GB disk | 8 GB | $1.01 | $0.14 | **$1.15** |

Changed blocks would save at most about 20 cents a month today. They cost a block map that must survive crashes, restores that need a whole chain, and locks to
extend on every link. A block is stored for at least 30 days anyway. **Look again when disk copies cost over $20 a month**, about 140 GB in use. The format has room: `PartList` already names immutable shared parts.

### Deleted data

A file deleted in the guest leaves its blocks behind, and the image never gives them back. So copies hold deleted data until the app overwrites it, plus the 30 days.
The host can't tell free blocks from used ones without parsing the filesystem, which it must not do. **We say so to the tenant, and we don't promise erasure from disk copies.** A tenant who needs it can fill the free
space with zeros and delete the file, which also makes the copies smaller. Giving guests discard needs Firecracker support.

## Turning it on, and billing

- **A project setting in the control store**, `disk_backup`, off by default. Not in `jkbase.toml`: it costs money, and a deploy token or an old branch mustn't change it.
- **The project's owner sets it** (`jkbase backup disk on|off`, console). An admin can too. Each change is logged with who and when.
- It covers the project's app disk. A dedicated database VM's disk isn't copied: managed databases have their own backups, always.
- **Off, or the disk deleted:** the job stops, then a retire note goes, so every copy is gone about 30 days later. On again starts a **new item** (`data-disk:<incarnation>`, as databases do), because
  copies arriving for a retired item raise an alert.
- **Billed on the image's allocated bytes** at each nightly copy, averaged over the month. Not on compressed size, which the tenant can't predict. Retired copies aren't billed.
- The [price](#decisions-for-the-owner) is one constant that the API, CLI and console all show before the setting is turned on.

## The keeper's check

In its throwaway microVM, on a scratch copy of the decrypted image:

1. `e2fsck -E journal_only`, as a real mount would do. A copy like this normally has a journal to replay.
2. `e2fsck -fn`. Clean is good; anything it would repair is bad.
3. Mount read-only and list the root.

Out of time or memory is `CouldNotTell`, never bad. The first copy is checked, then one a week, as designed for disks.

**A bad copy may mean a bad live disk.** If the live filesystem is damaged, every copy fails, the last good one is kept however old it is, and the owner is told that the *disk* needs attention. We don't open the tenant's own
databases: the check promises a sound filesystem as it was at one moment, no more.

## Restoring

### One app

`jkbase backup disk restore <copy>`, by the project's owner, typed confirmation. The newest good copy is suggested.

1. **Fetch first, app still running.** Decrypt and verify into a new sparse file beside the live image. Refuse if it doesn't fit on the server.
2. Write an intent row to the control store, so a crash at any later step is finished or undone at boot.
3. Stop the app, cancel any copy, and **delete its memory snapshot**: resuming old memory on another disk would corrupt it. This must come before the swap.
4. Rename the live image to `<id>.replaced-<time>.img`, and the new one into place. **The old disk is never overwritten.**
5. Cold-boot. The guest replays its journal and grows the filesystem if the disk has grown since.
6. If it doesn't start, or the owner says `undo`, swap back the same way.

The app is down for steps 3 to 5: a stop, two renames and a boot. The replaced disk is kept for 7 days. The boot-time sweep of `data-disks/` must learn both new names, and deleting the project deletes them. The app's *code* isn't
rolled back, so the command names the deploy that was live when the copy was taken.

### The whole server

[restore-control.md](restore-control.md) first. Then `restore-disk`, like `restore-db`: server stopped, choose the newest good copy per disk, check the total size, place each image, report what is missing. Memory snapshots died with the old server, so every app cold-boots.
A project that didn't opt in gets an empty disk and is listed.

### Apps whose managed database is on the same disk

- **The disk copy already holds the database, frozen at the same moment as the files.** Restoring the disk restores both, in step. The database's own nightly copy is **not** applied on top.
- `restore-disk` therefore runs before `restore-db`, and `restore-db` passes over a database that came back with its disk, and says so. Its copy stays available if the engine won't open.
- Restoring only the database afterwards is allowed, with a warning that gives both times.
- **A dedicated database is on another VM's disk**, so the two copies are never from the same moment. We take the disk copy right after the database's in the same turn, and the restore suggests the pair closest in time and shows the gap.
- Without disk backups, the database comes back alone, as today.

## What the tenant sees

`jkbase backup` and the console: on or off, last good copy, last attempt and why it failed, bytes in use, this month's estimate. A disk that isn't backed up is named as such, as now. And in plain words:

- Each copy is the whole disk at one moment, **as after a power cut**. SQLite and other databases recover from that; an app that writes files without care might not.
- The app pauses for a moment each night, usually a few milliseconds.
- Up to a day's changes can be lost. Deleted files can stay in copies.
- Never the keeper's raw reason text, which may quote other bytes.

## What the first version needs now

**Nothing in the format.** `ItemKind::Disk` exists, `CopyRecord::validate` accepts a disk as exactly one `Main` file, uploads above the single-file limit go in parts, and the keeper's report names records, not kinds. An 8 GB image fits all of it. Two rules
to confirm in the keeper before it ships (its deletion code wasn't written yet when this was, so neither is checked):

1. **A disk copy it can't check yet is `CouldNotTell`**, not good and not bad.
2. **A record it can't read or doesn't understand stops all deletion.** Otherwise a later record format, met by an older keeper, would leave its files looking unnamed, and they would be deleted once their locks ran out.

If changed blocks ever come, the keeper is upgraded before the server.

## Order of work

Each PR gets the adversarial review that isolation changes get.

| PR | What | Needs |
|---|---|---|
| 1 | **The dm layer** in `LocalLoop`: attach, detach, adopt, destroy, sweep at boot. No copies yet. On-box tests with re-adoption | – |
| 2 | **Moving running VMs**: `PATCH` at adoption. Handoff record gains the dm device. Sync before hibernation | 1 |
| 3 | **The freeze**: snapshot, per-VM lock, budget, marker, watchdog, recovery at boot, cancel. A test that kills the server at every step. **Measured on production's disks with a throwaway VM** | 1, 2 |
| 4 | **The setting**, catalogue item, usage figures, API, CLI, console | – |
| 5 | **The copy job**: owner turns, read cap, space check, seal, record, retire. Off unless the setting is on | 3, 4 |
| 6 | **The keeper's disk check** | the keeper and its microVM |
| 7 | **Restore one app**: fetch, intent, swap, undo | 5 |
| 8 | **`restore-disk`** for a lost server, runbook, one full rehearsal | 5 |

PRs 1 and 4 can start at once. PR 6 needs no other PR here. **Turn it on after 5, 6 and 8**: a backup nobody has restored isn't one yet. PR 7 can follow: until it lands, restoring one app
means `restore-disk` for that project alone, with jkbase-server stopped.

## Decisions for the owner

1. **A nightly pause of a few milliseconds, with a hard budget of half a second, for opted-in apps.** Recommended: yes. Without a pause, copies lose confirmed data.
2. **The price.** One copy costs about $0.14 per GB in use a month, two would cost $0.29. Recommended: **$0.30 per GB in use a month**, which covers a second copy later.
3. **Should a guest's `fsync` wait for the real disk?** Today a power cut can lose data an app was told is safe. Recommended: yes, as its own change, measured first: on hard disks each commit then costs a disk write, which will slow busy apps.
4. **Turning disk backups off deletes the copies after about 30 days**, the last good one too. Recommended: yes, stated when turning it off. Keeping them would mean storing data nobody pays for.
5. **A replaced disk is kept for 7 days after a restore**, not counted against the tenant's quota, one per app. Recommended: yes.
