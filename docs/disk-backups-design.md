# Disk backups: a nightly off-server copy of an app's data disk

Status: **the server's side is written, and off** (2026-12-25): nothing of it runs until the backup config says `offer_disk_backups = true` or a project has a [mail server's disk](#mail-disks), and the figures below are the prototype's. [The keeper's check](#the-keepers-check) is written too.
So is [`restore-disk`](#the-whole-server) for a lost server. What is still to come is in the [order of work](#order-of-work). This is step 4 of the
[slow-tier design's order of work](cold-storage-tier-design.md#order-of-work) and step 3 of
[storage-scale-out-design.md](storage-scale-out-design.md). Everything after "a file is ready to seal" (sealing, copy records,
locks, the keeper, retire notes) is that first document's and isn't repeated here.

## In short

- An app's VM stays on its plain loop device, as today. **For a copy it moves to a device-mapper `snapshot-origin` device over a second loop on the same
  image, and afterwards onto that loop.** Each move is one short pause and one Firecracker `PATCH /drives/data`. Apps without disk backups never touch any of this.
- **One condition says that nobody else can write**, whatever state the app is in: [the copier's loop is the only one on the image](#who-else-could-write-one-condition). It is asked of the kernel, not of our records.
- **Measured pauses: 15 ms there and 13 ms back at the median, 288 and 238 ms at worst**, on an overloaded development machine. A pause is cut off at 500 ms if the copier hangs.
  **Not measured on production's hard disks.**
- **232 of 232 copies were exact**: every block of a stamped file as it was at one moment, and every confirmed SQLite transaction there.
- At every instant of both moves, resuming the VM is safe. That is the whole recovery plan after a crash.
- **The guest isn't needed.** Its flush only adds data the app never asked to have made safe.
- **Whole disk every night, not changed blocks.** It costs about $0.14 a month per GB in use.
- **The first version of backups needs no format change.** There are two rules for its keeper to [confirm](#what-the-first-version-needs-now).

## What the disks are today

`LocalLoop` binds `{id}.img`, a sparse ext4 file, to `/dev/loopN`, and Firecracker opens that device as drive `data`. Two facts shape the design:

- **Written data waits in the host's memory.** Firecracker's default block engine writes through the page cache of the device it opened, and **each device has its own**. A snapshot
  below that cache misses confirmed data, and what it has isn't in order. So the VM must be paused and that cache pushed down first.
- **Images never shrink.** Firecracker offers no discard (`discard_max_bytes = 0`), so a block once written stays allocated.

## The approach

```
before   Firecracker ── /dev/loopA ── <id>.img
copying  Firecracker ── jkbdisk-live:<id> ── snapshot-origin ───┬─ /dev/loopB ── <id>.img
         copier ─────── jkbdisk-frozen:<id> ── snapshot (RO) ───┴─ /dev/loopC ── snapshot area
after    Firecracker ── /dev/loopB ── <id>.img
```

While a copy runs, the first write to each chunk copies the old contents to the snapshot area, so the copier sees the disk as it was. **The live
disk always holds the live data.** Nothing has to be merged back, and dropping the snapshot at any moment is safe. Both loops go through the image file's one page cache, so
they agree. The snapshot doesn't see writes through loop A, so it can be ready long before: **the moment of the copy is the pause of the move there.**

### Taking a copy

1. **Prepare, app running.** Check free space, preallocate the snapshot area, bind loops B and C, create both dm devices, already active. All that is slow happens here.
2. **Ask the agent to write to the disk** ([the disk check](hung-guest-design.md#when-it-is-asked)), for at most 3 s. An agent that can't tell of its disk, as an older one, is asked to sync instead (`/_jkbase/sync`), 3 s too, and whatever it says: go on. If the answer is slow in coming, nothing is moved, and the disk is tried again later.
3. **Move there** (below). From then on the guest is asked again, beside the reading.
4. **Read** the frozen device with `O_DIRECT`, compress, and seal to a temp file. **The copy counts only if the guest was well after the move.** Drop the snapshot and its area. **Only then upload**, so the snapshot
   lives for the reading, never for the network.
5. **Move on to loop B**, then remove the origin device. There is no hurry: without a snapshot the origin only passes requests through.

- **Holes are skipped** by walking the image with `SEEK_DATA` after the move. That is safe because nothing punches holes: a hole
  seen later was a hole at the freeze. If discard is ever offered to guests, the walk must move inside the pause. It reads the host's own file map, not the guest's filesystem.
- **Reading has a rate cap, 30 MB/s to start with.** The I/O priority of the copier's thread probably doesn't help: the loop driver's workers do the disk I/O. 8 GB takes about 4.5 minutes.
- **A disk with more than 27 GB in use can't be copied.** That is what 30 MB/s reads in the 15 minutes a snapshot may live, and it follows from those two settings (`DiskLimits::readable`).
  A bigger one is refused before its freeze, so its app never pays for a copy that can't end. The operator gets an error at once, its owner is to be told in fixed words, and it is looked at again after 12 hours.
  Allocated bytes count, and an image never gives any back: deleting files in the app doesn't help.

**Where it runs.** What is done to disks and VMs (`disk_copier.rs`) runs on the server's main runtime, never on the off-host job's thread: that has the lowest priority, and a pause would last as long as the host is busy.
The job asks for a frozen disk and gets the image, the view and a hold on the snapshot. Each such call has a deadline and goes to its end even if the job no longer waits. **The snapshot ends with the hold**, whether that is ended, dropped, or lost in a panic:
the app goes back to loop B and the devices go, by the same steps as [the sweep](#if-something-crashes), which goes on alone if that takes over a minute.

**What isn't copied now:**

- A disk whose VM is busy (being started, stopped or deployed) for 30 s, or whose last VM isn't proven dead.
- Any disk, while another's snapshot is in place, also one that a crash or a failed way back left.
- The disk of a running VM that hung after an earlier move, until the VM boots anew; and of any running VM, once that happened to several tenants in a night and until the operator says so ([the brake](hung-guest-design.md#when-it-is-asked)). Asleep, both are copied.
- If a foreign loop holds the image for a moment, the job tries again twice, 2 s apart. For anything else it waits for the [usual retry](#when-a-copy-fails).

### Who else could write: one condition

> **Loop B, bound by the copier for this copy, is the only loop device in the kernel bound to the image** (compared by device and inode number).

- **Every write to a disk goes through a loop on its image.** Our own code opens the file for writing only to create or grow it, under the lock. PR 1 makes attaching look at the size first, so that waking an app whose disk doesn't grow never opens it for writing and voids a copy.
- **The kernel unbinds a loop only when its last user has closed it and its cached pages are written.** So a loop that is gone has nothing left to write, whoever had it. One that is still there may have, and then there is no copy.
- **What comes through loop B comes through the origin**, so the snapshot keeps the old contents. Nobody opens loop B itself for writing while the snapshot exists, except [hibernation](#apps-that-go-to-sleep-or-are-asleep), whose VM never runs on it.

It must hold at the moment of the copy **and again when the reading ends**, with the devices' tables unchanged. An `inotify` watch on the image (`IN_CLOSE_WRITE`), set before the first check for a running and a sleeping app alike, covers the time between: a loop that came and went closes the
file. If anything fails, the copy is void: the temp file is deleted, nothing is uploaded, and it is tried again later. Twice in a row is reported.

| The app is | How the condition is met |
|---|---|
| Running | The `PATCH` takes Firecracker off loop A, which is then unbound in the same pause. It must be gone before the copy counts |
| Asleep or stopped | No loop is left. The copier takes the lock and the disk's lease, as a boot does, binds loop B and checks. The rest is the same copy, without a pause |
| Killed and still dying | Its loop stays bound until it is dead and its pages are written. Wait up to 10 s, else try later |
| Waking, booting, hibernating, being deployed | These hold the [lock](#one-lock-per-vm). When it is free, the app is in one of the states above |
| Adopted by a new server | The copier died with the old server, and [leftovers go first](#if-something-crashes). Then as running |
| Deleted or restored | The copy is cancelled first |
| Run by another, older server | It can't get the disk's lease while the copier holds it. If it attached anyway, that is a second loop |

**Tested with real VMs.** Firecracker killed under heavy writing, its disk released at once, and a copy started without waiting: without the condition 8 of 9 copies were bad; with it 14 of 14 were exact, one on the slow disk, after a wait of 11 to 100 ms. Another process
holding loop A, or a second loop there from the start: the move was void. A second loop that came and went, one that stayed, the previous version's attach, and the image opened for writing: each voided the copy at its end. Only reading the image didn't.

### A move

1. **App running:** the only loops on the image are A and B, or on the way back B. Push the left device's cache down (`sync_file_range`), and empty the other's (`BLKFLSBUF` until `cachestat` counts no pages). Going there, **open loop A and check that its backing file is this image**, and write loop B into the holder and handoff records.
2. **Pause.** Push the left device down again. It must have no unwritten page, and **the device it goes to no cached page**. Else don't move.
3. **`PATCH /drives/data`.**
4. **Going there: unbind loop A through the descriptor opened in step 1**, close it, and wait, 100 ms at most, until [the condition](#who-else-could-write-one-condition) holds. If it doesn't, the copy is void and the app runs on through the origin.
   The copier then goes on unbinding A the same way until it is gone; only then can the way back begin.
5. **Commit**, then resume.

The empty cache is what makes the way back safe. While the app was away, a page left in the other device's cache has gone stale, and the app would read it. **With the rule switched off and a page left there, the guest read
686 stale blocks**; with it, none in any test. It is checked inside the pause, because any other reader of the device can bring pages in. A move that doesn't happen costs a few milliseconds of pause and is tried again;
meanwhile the app runs on where it is. Our own code opens these devices read-only, except Firecracker.

- **Ending on loop B** means one binding per copy, and the same way back whether the app ran, slept or woke meanwhile. The records name loop B from just before the move there (a move given up puts loop A back). Once unbound, loop A's number may be another tenant's at once, so nothing refers to it by number any more. The descriptor is what makes the unbinding safe: while it is open the number can't be freed, even if Firecracker's closing it was the last use.
- **Pushing down is not a disk flush.** It ends in the image file's page cache, so the pause doesn't wait for the platters unless the kernel is throttling writers.
- **Nothing is ever suspended.** No dm call happens inside a pause, so there is no state in which Firecracker can't be killed or resumed.
- **A failed `PATCH` changes nothing.** Firecracker opens the new device before it lets go of the old. Tested both ways with a missing device: it answers 400 and the app runs on.
- `cachestat` needs Linux 6.5; `mincore` on a mapping of the device is the fallback. PR 2 checks production's kernel for it and for how it unbinds loops, with a test in which Firecracker dies just as its loop is being unbound: no written page may be lost.

### The budget is hard

A pause may last **500 ms**. All requests of one pause go over one API connection, and one mutex guards both that connection's sending side and the pause's state:

- The watchdog takes the mutex, turns `FROZEN` into `VOID` and sends the resume. From then on every send is refused.
- **The copy counts only if its thread turned `FROZEN` into `COMMITTED`** under the same mutex, after the last check. Only one of the two can happen, so a thread that stalls and wakes late can't bless a torn copy.
- A `PATCH` sent before the resume is carried out before it, in order. The VM then runs on the new device, which is as good a place as the old one, since step 2 was passed before the `PATCH` was sent.

The watchdog doesn't wait for the copier: it resumes the VM even while a push-down hangs. In 45 round trips with stalls put in at random places around a 100 ms budget, no pause exceeded 102 ms, no void copy was
accepted and no accepted copy was wrong.

**It can't cut short what Firecracker itself does.** Firecracker does its guest's I/O on the thread that answers requests, up to a queue's 256 requests in a row, and the `PATCH` and the resume wait behind that. With 1 s added to each request, one pause
lasted 1,012 ms, 957 of them waiting for the resume's answer.

So a pause can last longer than the budget. What is done about it for a jailed VM:

- **A jailed VM's Firecracker logs warnings and errors only.** At its default level it writes a line per API request, one of them with the VM already paused, and its log is a file on the same disk: by its source, a slow write there keeps the VM paused. A pause was once cut off because Firecracker took 3 s to begin it. That fits, but wasn't seen again with either level, so the cause isn't proven.
- **A disk that is too slow just now costs no pause.** Ahead of it Firecracker must answer and the pages be pushed down within half the budget, in one of three tries. Else nothing is paused, the move fails with its reason as any other, and is tried again later.
- **A move that failed.** There: no copy is made, the VM runs on where it was, and the disk is tried again after 5 minutes, then at doubling intervals. Back: the frozen view and its area go first, so nothing fills up, and the sweep asks again every minute. After an hour the log has an error.
- **A guest that hangs after a move.** There: the copy is void. In any case the VM is moved back once the reading ends and it is told how the guest is, and then no later than 40 s after the move. It is not moved again until it boots anew. What was found is in the log, as an error with the VM's name.
- **A jailed VM that is only slow is waited for.** One that doesn't resume is asked for up to 2 minutes while its threads wait for a disk, and only then stopped and cold-booted.

**The guest's I/O runs on until the pause,** a jailed VM's as an app's. In the pause none of it is done: Firecracker's API adapter keeps the event loop to itself until the resume, and the drives are served only from that loop (v1.15.1, `ApiServerAdapter::process`). So nothing is written while a paused VM changes its device, falling asleep too: what waits in the guest's queue goes to the device it resumes or wakes on. The on-box test `a_jailed_vms_sleep_is_called_off_during_its_copy` checks this with writes that wait in the queue; run it before taking another version of Firecracker.

**Holding a jailed VM's I/O off the pause was tried and dropped** (28 December). A rate limiter on each drive was to shorten the wait for the resume. Once Firecracker logged no request, that wait was as short without it. With 5, 20 and 50 ms added to each request:

| | With the hold | Without |
|---|---|---|
| Pauses | 132 | 128 |
| Longest | 86 ms | 202 ms |
| Cut off at 500 ms | 0 | 0 |
| Longest wait for the resume | 20 ms | 19 ms |

It saved a little pushing down in the pause (35 against 181 ms at worst), at the risk of a VM whose disks stay held.

**An app's VM is moved as before:** no move is refused for a slow disk, and one that doesn't resume is asked once more and then stopped. The log says so if Firecracker was slow to answer just before.

Each pause leaves one line in the log with the time of each of its parts: `paused a VM to move its disk`.

**What a jailed guest notices is more than the pause.** One with 8 writers, a syncing one and readers of both drives timed itself (28 December, 0 to 3,000 ms added to each request, 24 round trips begun):

- The longest pause by the server's clock was 64 ms, and none was cut off. 3 moves weren't begun.
- By the guest's own clock it stood still for up to 528 ms from a pause on, 711 ms in the comparison above. The first of these pauses took 52 ms by the server's. **Most of the rest is its CPU's own wait for the disk.** A later run without the hold (24 pauses, 115 ms at most) measured it: of the longest standstill from a pause on, 561 ms, it was 352 ms, and of the next, 490 ms, it was 409 ms. Where the CPU didn't wait for a disk, the guest stood still about as long as the pause. What it waits for is likely its console, as below: that thread was seen waiting for the file system's journal and for unwritten pages.
- The slow-disk test takes that wait off the standstill, but never more than the longest one it saw before a move with the same delay. So what a move adds to it still counts.
- It also stood still with no pause near: for up to 240 ms with nothing added, 1.1 s with 1 s added, and 3.5 s with 3 s added. **Its console is one cause:** Firecracker writes it to a file on the same disk, on the thread of the VM's only CPU. A pause asked for just then waits for that write. So a disk that hangs can hold such a guest for as long as it hangs, with or without a copy.
- If Firecracker answers nothing for 10 s, the move is over and the VM is asked again as above.

### Names

Every device-mapper device this design creates **must have a name starting with `jkbdisk-`**. After that comes the role, then a colon, then the id: `jkbdisk-live:<id>`, `jkbdisk-frozen:<id>`. Ids can't contain a colon and the role comes first,
so no id can produce another's name. The longest id fits. Snapshot areas live in a directory per id, outside `data-disks/`.

A name is never trusted alone. Before every operation on a device, its table must be exactly the expected type over a loop whose backing file is this image (by device and inode number). Anything else: refuse and report. The copier keeps loop B open from the moment it
is bound, and loop A from before the move until it is unbound, so nobody can free either number for another tenant in between. **No loop is ever unbound by number alone.**

### One lock per VM

One async mutex per VM id, taken before the platform lock and held through the whole of: **wake, cold boot, self-fence, hibernate, stop, deploy, delete, growing the disk, each of the two moves, building or removing the devices, and a restore from stop to boot.**
Whoever gets it looks at the VM's state and incarnation again.

- **A wake runs in its own task**, which keeps the lock until the VM runs or its Firecracker is dead. A client that hangs up only stops waiting. Attaching a disk also waits until no loop is left on the image, 10 s at most, and then fails with an error rather than go ahead.
- **The lock is taken once, at the outermost call.** Inner functions, such as the deploy inside a wake, get the held guard as an argument and never lock.
- **Reading a copy doesn't hold it, nor does binding loop B for a running app**, which can take a minute on a busy disk. Whoever then takes the lock to stop or attach cancels that preparation. The same goes for a sleeping app: a wake doesn't wait for it.
- **A copy tries for the lock, it never queues.** Queueing would call off a sleep, and a copy is no reason to keep an app awake.
- **While the devices exist, attaching the disk returns the live dm device**, never a new loop, so no write can pass by a snapshot.
- Delete, restore and growing the disk **cancel the copy**: swap the snapshot's table for `error`, the reader gets `EIO`, remove. That took 0.3 s. Then they go on.
- The platform lock is never held during a pause, so one slow disk doesn't stall other apps.

Fencing stays as it is: `adopt_writer` still demands that Firecracker has exactly the recorded loop open. The server brings a VM onto loop B before adopting it.

### Apps that go to sleep or are asleep

- **Hibernating during a copy:** in hibernation's own pause, push the origin down, `PATCH` to loop B, then take the memory snapshot and kill. So a memory snapshot always names a loop's path, as today, and the copy reads on.
- **A hibernation that is called off or fails** lets the same VM run on. Before the `PATCH` it is still on the live device, and the copy goes on. After it, answered or not, the VM may write past the
  snapshot from its first write on: **so the copy is void and the frozen view gone before the VM is resumed**, and if the view can't be dropped within 10 s the VM is killed and boots anew. It then runs on loop B, as after the way back.
  Its pages are written ahead of the pause, from the live device as from a loop. What is left may take 10 s of the pause, less than anybody who waits gives a sleep (15 s), and a visitor ends it at once; then it runs on and sleeps later. One that must stop is killed instead, and boots cold with all its confirmed writes. One whose guest is owed a write error can't change devices: it is synced, which tells the guest, and stopped.
- **Waking during a copy:** attach returns the live dm device, and a wake already repoints `data` before it resumes. It takes over the copier's lease, and the empty-cache rule applies to that `PATCH` too. Tested with the copier still reading, 4 of 4 copies exact.
- **Add a sync before hibernating**, for at most 3 s: hibernation doesn't flush the guest, so the disk of a sleeping app is as after a power cut. Everything the app had confirmed with `fsync` is there, but newer writes are only in its memory snapshot.
- Copying only sleeping apps isn't enough. A busy app may never sleep, and it has the most to lose.
- **A disk unchanged since its last good copy** gets a new record naming the same file, with nothing uploaded. Unchanged means: no loop on it, not attached since, and the image's inode, size and modification time are the same, so that an older server's work isn't missed.

### The limits on a hostile guest

| It tries to | What stops it |
|---|---|
| Lie about, stall or refuse the sync | Nothing depends on it. 3 s deadline |
| Lie about its disk, or say nothing | It loses its own copies, no one else's. If it says it wrote and no write arrived at the new device, the copy is void |
| Dirty its cache to stretch the pause | The hard budget. Its own copy is void and it is tried again later |
| Write flat out to fill the snapshot area | The area is preallocated: the disk's size plus 2%, at most 2 GiB. A disk up to about 2 GB can't overflow it. A bigger one that does loses **its copy**; its app runs on |
| Fill the server | One snapshot at a time on the whole server, and at most two sealed disks waiting to be sent. No copy starts unless the area and the sealed file fit with 20% of the server's disk still free |
| Slow the server with copy-on-write | At most 2 GiB of extra reads and writes, once a night |
| Saturate the disks so that nobody is copied | **No copy is skipped because the host is busy.** Each disk is tried, and its pause covers only its own few unwritten pages. A void or refused move is tried again after 5 minutes, then at doubling intervals, all night, in its own owner's turns. Sleeping disks need no pause |
| Hold up other owners' copies | A disk copy uses its owner's turn in the existing rota ([copy turns](cold-storage-tier-design.md#the-life-of-a-copy)), one disk a turn, and an owner that overruns sits out turns. Reading ends after 15 minutes at the latest. [Small disks don't wait for big ones' uploads](#two-lanes) |
| Pick an id that clashes with another's devices | [Names](#names) can't collide, and tables are checked |
| Attack the host through the disk's contents | The host treats it as bytes: never mounts it, never runs `fsck` or `debugfs` on it. Only the keeper's throwaway microVM opens it |
| Fill the bucket | Two uploads a day per disk, and per owner two for each disk whose backups are on now. **An upload counts from its start**, whatever comes of it, so turning backups off and on buys none ([below](#unfinished-uploads)). Apps' and mail servers' disks are counted apart. Copies of disks whose backups were turned off and of deleted projects count too: after that their owner's other disks of the kind may wait up to a day for their next copy, which the log says once a day for each disk and reason, and again after a restart of the server. Whatever it waits for, a disk without a new copy for two days is reported as late |

The reading step can't be split between turns, as the frozen view would have to stay. So `L` in that document's delay bounds becomes at least 4.5 minutes when somebody has 8 GB in use.

### Two lanes

A turn is one disk's reading **and** its upload, which for a big disk takes hours at the job's read limit. So disks are copied in two lanes, each with its own owner turns: those with up to 2 GB in use, and larger ones.

- **One lock for both**, from the look for other snapshots and the space check until the snapshot has ended. So there are never two, and a small disk waits for one reading of a big one a turn at most (15 minutes), never for its upload.
  That wait isn't charged to its owner.
- **A disk stays in the lane that first found it due** until it is copied, however its size changes, so it is copied once. Only one that has grown past 2 GB by its freeze is handed to the other lane, and never back.
- **Space:** the other lane's sealed file is complete by the time the lock is free, so the space check sees it as used.

### Unfinished uploads

A sealed file over 1 GiB goes up in parts. The upload is given up when backups are turned off or the project is deleted, and cut off when the server stops. The parts already sent then stay at the provider, paid for by us, until the bucket's
[rule for unfinished uploads](cold-storage-tier-design.md#setting-up-a-backup-bucket) ends them 7 days after the upload began. Until then no listing of files shows them.

- **What an owner can cause is bounded by the allowance**: two uploads begun a day per disk, given up or not, so parts of about 14 of them at a time.
- **The price of that:** a disk whose upload failed twice in a day isn't tried again until the first of the two is a day old, also when the provider was to blame. So the second waits for hours after the first, [see below](#when-a-copy-fails).
- A smaller file goes in one piece, and cut off it leaves nothing. If it lands as backups are turned off, it is locked for its 30 days with no record, counted all the same, and then the keeper deletes it.

### When a copy fails

- **Before its upload began** (freezing, reading, sealing): again after 5 minutes, then twice as long each time, up to 12 hours. Nothing of the day's allowance is used.
- **Once its upload began,** whatever then failed: not before 4 hours have gone by (`DiskLimits::send_again`). An outage of an hour or two at the provider so costs one of the day's two uploads, and that night's copy comes hours late. Tried again within minutes, both would be used up.
- **A restart** forgets all but that last wait: a started upload with no copy is in the control store, and the wait goes on, counted from the upload's start. That holds for an upload the restart itself cut off, too.
- If the second upload fails as well, the next one is a day after the first: **there can then be about two days between two copies.** At two days it is reported.

## If something crashes

Four rules decide everything here:

- **An app without a device of a copy is started as if this feature didn't exist.** A copy pauses a VM only while its devices exist, so the names of the host's dm devices tell; nothing else is looked at, waited for or written. The one exception is a VM that [the disk check](hung-guest-design.md#2-getting-out) took a step for: it is asked whether it is paused.
- **No app is stopped because a disk is slow.** Nothing is written before a VM is adopted. One is stopped only if it stays paused, or if it is on a live device that can't be recognised.
- **Only a live device somebody has open can delay or fail a boot,** as that may be a writer. A frozen view, its reader or a failing table can't.
- **No confirmed write is lost, no failed one hidden, there are never two writers,** and the sweep leaves no VM paused.

**The new server's first act**, before it adopts, reaps or boots anything, for each VM with a handoff record whose disk has such a device:

1. If Firecracker says `Paused`, the old server died in a pause. **Resume it.** (Hibernation removes the handoff record before it pauses, so its VMs are never resumed by mistake.)
2. If there is a live device and its table is right, make it known, as the server that made it knew it.

Both are done side by side, so that neither waits for the other: a Firecracker that is slow to answer may well run again when it is adopted, and it is adopted on a live device only if that is known.

The start waits at most 15 s for all of them together, and nothing in it writes to a disk. Then **adoption takes each VM where it is**: on the loop its record names, on another loop of this image if the server died in a move, or on the live device, whose loop B the record names. That one counts as a copy whose copier gave up.

After that the **sweep** does the rest, in the background and again until it is done: it moves a VM off the live device on to loop B, as at the end of any copy, and removes every `jkbdisk-*` device whose table checks out, its loops, and all areas. If the image was deleted, its path as the kernel still shows it for the loop (`… (deleted)`) must be this id's. Leftover devices are never used for a copy again. A server killed inside a call can also leave a device without a table, or one with a table that waits to be swapped in; that table is checked in the same way. The sweep runs on while the server does, for a copy whose copier died without it. It holds only that app's lock, normally for less than a few seconds (writing the app's pages down stops after 2 s and goes on at the next try), and a boot of that app removes the same by itself. If a VM doesn't run after its way back, the sweep resumes it, or else kills it, and the app boots anew as after any crash.

A frozen view that is dropped gets a table that fails, and its area is deleted at once. A reader that still has the device open holds nothing then: the device goes when the sweep finds it closed. Until then no new copy of that disk starts.

| When | What happens |
|---|---|
| Server killed before, between or after the moves | As above. **Tested by killing it at eleven points**, from "devices built" to "on loop B": all eleven VMs ran on without a restart and were adopted, with nothing lost |
| The same, and an **older server** starts | It adopts a VM that is still on its own loop. It stops any other, and then **refuses to boot it**, and any app whose disk still has the devices: it waits 10 s for the loop under them, which never goes ("still in use by /dev/loopN"). Nothing is lost, but the app is down until the devices are removed, [see below](#going-back-to-an-older-server). Tested at each phase |
| Server restarted or stopped in the planned way | It ends its copies first, 3 s at most: views dropped, VMs back on a loop, devices removed. An app whose turn hangs holds up no other's. The next server, older or not, finds no VM and no loop on them. Tested at each phase. A frozen device that a reader still has open may stay: it holds nothing, hinders no boot, and a newer server's sweep removes it |
| Rolling back with no copy running | Nothing to do: VMs, records and memory snapshots are as today |
| Firecracker killed at any point | The kernel writes a device's cache down when its last user closes it. The next boot uses the dm device if a copy is running, else a new loop. Tested at four points |
| The VM dies while it is copied | Proven dead, by pid and start time, it has nothing open, and its copy's devices go like any other's. The frozen view and its area go first in every case, so a VM that can't be moved or looked at is in no other disk's way |
| Firecracker killed, or a wake given up, just before a copy | No copy until its loop is gone. [Tested](#who-else-could-write-one-condition) |
| Server gone while it writes a running app's pages down, for a move or before a sleep | A mark in `/run` stays, as if a write had failed: nobody can tell the two apart. The app runs and sleeps as ever, but has no copies until it boots anew. A planned exit waits up to 3 s for such a push to stop, and then none stays. A server's start deletes the marks of VMs that are gone |
| Host crash or power cut | All dm and loop devices are gone. The image is the live disk, as today. The snapshot isn't persistent, so nothing can bring an old one back |
| The way back keeps failing | The app runs on through the dm device, reported after an hour, and no new copy of it starts. We never restart it for this: its next sleep, deploy or stop ends it |
| Snapshot area full or failing | The kernel marks the snapshot invalid, the reader gets `EIO`, the copy fails. Tested: the app ran on and its disk was intact |
| The copy can't be sealed, uploaded or recorded | Snapshot dropped. Tried again after minutes, or after hours [once its upload began](#when-a-copy-fails); reported after two days as for any item |

A planned restart waits for a pause in progress. It doesn't wait for a copy to be read: it ends it.

### Going back to an older server

- **Not to one from before project generations** (7bade8a5). It drops the generation from each project it writes, and the next start mints another: to everything that goes by it, all backups included, that is a new project of the same name, and a disk kept by `restore-disk` is deleted as a former project's.
- **First of all, take the `offer_disk_backups` line out of the backup config**, if the older server is from before disk backups. It refuses a config with a setting it doesn't know, and doesn't start.

- **From a server that runs:** stop or upgrade it in the usual way. If it logs `a disk copy's devices stay for the next server`, do as after a crash.
- **After a crash:** start the newer server once more, let it come up, and stop it in the usual way. Then start the older one.
- **If the newer one doesn't come up, or the older one runs already:** for each name that `dmsetup ls` shows with `jkbdisk-`, the frozen ones first: `dmsetup remove --retry '<name>'`. A live device that is busy still has its app on it: the older server stops that app when it starts, and the device can go then. The app boots at its next request. Then delete what is left in `disk-areas`, next to `data-disks`. A newer server also does all this by itself when it starts.

## What was measured

On the development machine: kernel 7.0, NVMe, Firecracker 1.15.1, load 30 to 60 on 32 threads, with up to four test VMs side by side. The guest had 2 vCPUs, 256 MB and a 1 GB disk, and ran three writers without a break: SQLite
transactions (WAL, `synchronous=FULL`); 4 KB blocks at random places in a second file, each stamped with run, place, sequence number and checksum; and 20 MB/s of other writes. The first two reported each write over vsock **after** it was confirmed.
The guest also read its stamped blocks back all the time and compared them.

These 232 round trips kept loop A bound and went back to it. **With the moves as described now, 44 round trips** gave pauses of 20 ms there and 141 ms back at worst, 2 ms of it at most for unbinding loop A. All 24 copies checked were exact. Four more on the slow disk: 43 and 29 ms at worst.

| | Moves | Median | 99% | Worst |
|---|---|---|---|---|
| Pause there | 232 | 15 ms | 184 ms | 288 ms |
| Pause back | 232 | 13 ms | 174 ms | 238 ms |
| For comparison, a permanent dm layer (one pause) | 232 | 6 ms | 54 ms | 93 ms |
| **Slow disk** (30 ms added to each request, 4 at a time), quiet app: there / back | 13 each | – | – | 182 / 99 ms |

- **What the app notices is more than the pause.** On a quieter machine (30 round trips, medians 13 and 8 ms) the longest gap between two commits in the 4 seconds around a move was 131 ms at the median going there and 86 ms coming back, 420 ms at worst.
  Without a move it was 10 ms, 325 ms at worst. In a closer look at 10 trips, the longest gap mostly came 1 to 3 s after the pause, not in it. Likely, but not proven, it is the first write to each chunk copying the old one.
- **Nothing is written late.** In 400 pauses under load, Firecracker wrote no page after the pause was answered and the push-down done.
- **Copies exact: 232 of 232**, and 232 of 232 with the permanent layer. After journal replay `e2fsck -fn` found nothing; the stamped file was **exactly** the state after some write no older than the last confirmed; SQLite was sound, with
  every confirmed transaction. The live disks passed the same check at the end, and no guest ever read a stale or lost block.
- **The check can fail.** Without the push-down in the pause, 5 of 5 copies were bad. Without the empty-cache rule the guest saw stale blocks.
- **On the slow disk** the app had other trouble than the pause: preparing took 9 to 53 s, nearly all of it binding the second loop, and single commits stalled for up to 14 s meanwhile. But that disk stalled them for up to 9 s with no copy at all. Five of the 13
  round trips had a neighbour on the same disk writing as fast as it could; none was void.
- **Commits while a copy is read** (first round, same snapshot mechanism): rate and 99th percentile unchanged on NVMe. With 8 ms added to each request, single commits stalled for 38 to 1,625 ms, against 3 to 17 ms without. Chunks of 4, 16 and 64 KB
  all did it. We start with 64 KB, as it means fewer seeks.

**What this can't say.** A delay with a short queue isn't a hard disk with seeks. The stalls are the risk, more than the pauses. So before any tenant's disk is copied, PR 2 does 100 round trips on production's disks, over several nights, with two throwaway VMs that commit all the time, one of them copied. **It passes if**

- 99% of the pauses are under 300 ms and at most 1 move in 20 is void, and
- no commit in either VM takes over 2 s, or over the worst one in an equally long time without copies, if that is more.

If it fails: write the image back in small steps before binding loop B, which is nearly all of the preparing time, then lower the read cap, and measure again. If it still fails, the feature stays off and the owner decides.

## The alternatives

| | For | Against |
|---|---|---|
| Pause for the whole copy | Simplest, no new layer | 1.6 s for 258 MB on NVMe. At 100 MB/s, 1 GB is 10 s and 8 GB is 80 s. Fine as a manual stopgap, too long every night |
| Images on a reflink filesystem (XFS, btrfs) | Instant, no copy-on-write area, simplest code | Production is ext4, so it means moving every image to a new volume, with the apps stopped. Live images then fragment, which hurts on hard disks. It still needs one pause and push-down. **The better choice for a new server**, behind the same interface. Not measured |
| **A permanent dm layer** under every disk (this document's first version) | One pause per copy instead of two, and shorter | Every app depends on it, copied or not. Running VMs must be moved onto it, and a rollback cold-boots every app. It suspends the device inside the pause: a server killed there leaves a VM that can be neither resumed nor killed until someone resumes the device, which an older server doesn't know. Works, 232 of 232 |
| `PATCH /drives` onto an overlay | Only one dm device | The live writes then sit in the overlay: if it fills, **the app** gets I/O errors, and they must be merged back |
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

- **A project setting in the control store**, `disk_backup`, off by default. Not in `jkbase.toml`: it costs money, and a deploy token or an old branch mustn't change it. The setting is the project's live disk item itself: on is one, off is none. The operator-only `offsite_backup` flag in the project's row, and `PUT /projects/{id}/offsite-backup`, came before it and are gone; a row that still has the flag loads, and the flag counts for nothing.
- **The project's owner sets it** (`jkbase backup disk on|off`, console). An admin can too. Each change is logged with who and when.
- It covers the project's app disk. A dedicated database VM's disk isn't copied: managed databases have their own backups, always. A mail VM's disk is no part of this setting either: it is copied always, see [Mail disks](#mail-disks).
- **Off, or the disk deleted:** the job stops, then a retire note goes, so every copy is gone about 30 days later. On again starts a **new item** (`data-disk:<incarnation>`, as databases do), because
  copies arriving for a retired item raise an alert.
- **Billed on the image's allocated bytes** at each nightly copy, averaged over the month. Not on compressed size, which the tenant can't predict. Retired copies aren't billed.
  - A copy counts from when it was sent until the next one, the turn-off, or two days later (when a copy is called late), whichever comes first. So **nights without a copy cost nothing**, whatever stopped them.
  - **A copy found bad or lost isn't billed**, and is again if it turns out good. So a figure already shown can change, a past month's too: an invoice needs a rule for that. A copy deleted once its 30 days are over was there while it was billed, and stays billed.
  - **A wrong clock is only partly caught.** Nothing is billed before the recorded turn-on, nothing twice, and nothing after the last copy if the turn-off is dated in the future or over two days after that copy. So turning off after more than two days without a copy also drops what that last copy was billed.
  - **Accepted:** a clock wrong by days can bill up to two days too much for each stretch it was wrong. A copy or turn-off dated ahead is billed once its date has passed, so a cost can appear weeks after the turn-off. A turn-on and first copy dated behind are billed before the real turn-on, on top of the right days.
  - **Accepted:** turned on before the nightly copy and off after it, every day, an owner pays for minutes while we keep about 30 copies. The daily limit on copies bounds it.
- **The price is the one the owner agreed to**, kept with the item, until they turn it off. If the item doesn't say (an older server's rewrite drops it), it is the first price there was, never a later, higher one.
- The [price](#decisions-for-the-owner) is one constant that the API, CLI and console all show before the setting is turned on.

## Mail disks

The disk of every mail VM ([managed-mailboxes-design.md](managed-mailboxes-design.md) §7) goes through the same job, lanes, limits and record as an app's. What differs:

- **No setting.** Every project whose mail server came up once has an item, `ItemKind::Mail`, `mail-disk:<mbx_id>`, made and retired by the mailboxes' own life (`store/mail_disk_copy.rs`). `jkbase backup disk off` doesn't reach it, nor does `offer_disk_backups` in the server's config: with off-site backups configured at all, mail is copied. It isn't billed, and its copies count against no quota nor against the app disk's two a day; it has two a day of its own.
- **Turns of its own.** A tenant's mail disks and its apps' disks take turns as if two owners had them. So a slow or broken app disk never delays its owner's mail, and mail delays an app by one turn at most.
- **More than about 27 GB in use is never copied,** as with an app's disk (30 MB/s for 15 minutes). A state of its own, `too-big`, for owner and operator. A mail disk is 512 MiB and 1.25 times the sum of its mailboxes' sizes, and counts in full against the project's storage. So it gets there only if the operator raises that quota well above the default of 16 GiB. Lifting it takes a faster read or a snapshot that lives longer, with more room for what is written meanwhile and for the sealed file; or copying only what changed.
- **The VM is asked about its disk before and after the move,** as an app's is ([the disk check](hung-guest-design.md#when-it-is-asked)), but waited for longer before it, as one that hangs is copied too (the table below). An agent that can't tell of its disk is told to flush, for at most 3 seconds, and nothing depends on that answer. A copy is there once the provider holds the file; whether it can be read, only the keeper says. The host never mounts the disk.

| When | Then |
|---|---|
| The mail server is being upgraded (`MailboxPlane::disk_in_between`, which any other state with a half-changed disk has to join) | No copy is begun, and one frozen just as an upgrade began is thrown away: the disk may be half of one version and half of the next. No failure; asked again a quarter of an hour later. An upgrade that never ends is alerted as a late copy |
| A restored disk is being placed, or the steps after that are outstanding ([managed-mailboxes-design.md](managed-mailboxes-design.md) §7) | No copy is begun, as in an upgrade, nor kept if this turned out during the freeze: it would be the newest, and taken for a good one. By the mailboxes' row **or** the mark beside the disk, as a control store put back from before knows nothing of the restore. State `on-hold`. The last copy stays what it was, and two days after it owner and operator are told it is late, so a restore nobody finishes is noticed. A copy under way never meets a disk being placed: that is done with the server stopped, so the copy is gone |
| The file beside the disk is missing or damaged, or names other mailboxes | A failure, tried again as below, and no copy: whose disk it is, or whether a restore is through, can't be told |
| The VM sleeps | The sleeping disk is copied, without waking it. Unchanged since the last copy: a new record of the same file, nothing uploaded. After a restart of the server each disk is copied whole once |
| The VM hangs | Copied all the same, if it hung before: it is asked for a minute and a half at most to tell that from a slow disk. **Not if it is silent and may be short of CPU:** then it can't be told, and that try has no copy. It is a failure like any other, tried again as below, and reported from the second in a row on. If it was well and hangs since the move, the copy is void, and it isn't moved again until it boots anew: until then its disk is looked at every 15 minutes, which is no failure. If the VM can't be moved to the copy's device, that is a failure: tried again after 5 minutes, then twice as long each time, up to 12 hours |
| Mailboxes are switched off, or the approval is revoked | The disk stays, so its copies go on as for a sleeping VM. **Not if it was put back from a copy and isn't through:** nothing carries on a restore while mailboxes are off or revoked, so it stays `on-hold`, and is late after two days, until they are on again. The last good copy is kept |
| The project's mailboxes are deleted by themselves, or with the project | The item is retired in the same transaction. A copy under way ends and isn't recorded. The keeper deletes the copies about 30 days later |
| Mailboxes are made anew | Another `mbx_id`, so another item, without the old one's copies |
| A server from before this deletes or remakes the mailboxes | It leaves the item. The next server that knows of them retires every item whose plane is gone or another, as it opens the store |
| The row of its item, of a copy or of an upload can't be read | That disk isn't copied, all others are ([What can't be read](#what-cant-be-read)). The owner's page says `unreadable` of the mailboxes alone |
| The row of the mailboxes can't be read | It isn't known whether there is a disk, so none is copied, and nobody else's copy is held up. `unreadable` for the owner; an alert to the operator, kind `mail` |
| The server restarts during a copy | That copy is gone; the VM is put back by the next server ([If something crashes](#if-something-crashes)), which tries again: at once, or 4 hours after the upload began if one had |
| No room for the snapshot, or for the sealed file | A failure "no room" before anything is frozen; tried again as above |
| Two rounds at once | The two lanes share one lock for the snapshot, and a disk is in one lane at a time: one copy |
| No copy is ever finished | An alert to the operator, and `LATE` for the owner, after two days without one, counted from when the mail server first came up if the job never looked at them: `never-copied` or `no-new-copy`, kind `mail`. If copies arrive but none is found good, after ten |

**What is told.** `GET /projects/{id}/backup` has `mail` as soon as there is a mail disk (`MailBackup`), apart from `items`: a `jkbase` from before it would call any checked copy in there "good", and ignores a field it doesn't know. The operator has the same per project under `backup` in `GET /admin/mail/planes`, and the alerts in the backup status.

| `state` | Then | Lost with the server's disk |
|---|---|---|
| `copied` | There is a copy, and another when due | All mail since `last_copy` |
| `no-copy` | None yet, or none that isn't known to be bad or gone | All mail |
| `too-big` | No new copies | All mail since `last_copy`; without one, all |
| `on-hold` | No new copies until the disk's restore or its server's upgrade is through | The same |
| `off` | This server sends no backups away | The same |
| `unreadable` | The server can't read its own records of it | Not known |

- `last_copy` is the last copy not known to be bad or gone, checked or not. `last_checked` is the last one the keeper passed, maybe an older one, with `read`, what the check looked through: `mail`, the letters, and with the verdict's `whole_store` `calendars`, `contacts` and `files` too. A verdict without it counts as letters only. Of many letters and files most checks open a sample, and the command line says so. Both facts are kept with the verdict (`CopyVerdict`), never taken from the keeper's words.
- `newest_may_be_missing` is `true` for a copy whose mail log ends in the middle of a write: it opens, and the newest changes may be missing, amount unknown. `false`, only with a whole store read, means that the log shows no sign of it, which is no proof. Else it is left out, and said not to be known. So a copy is never just called good.
- `late`, and `last_attempt`: how the last try ended. The operator reads why it failed; the owner reads `too-big`, or else only that the server couldn't make the copy.
- `jkbase backup` and `jkbase mail admin planes` say what would be lost in the words of that table, with the last copy's own age, never as a fixed "up to a day".

## What can't be read

A row of the control store may be corrupt, or written by a newer server. The rule (P0-CAT-3, `store/catalogue_read.rs`): **it costs its own thing's backups, and nothing else.** It holds for app disks, mail disks, databases and files.

| What can't be read | Its own thing | All else |
|---|---|---|
| An item | A disk: its copy fails, waits and takes its owner's turn as any failure does. A database or files: no new copies, and no second item. If the row doesn't even say what it is of, the data disk's copy fails (only one is ever paid for), and a database, files or a mail disk get an item anew | Goes on, in every project |
| A copy, or an upload | The disk's copy fails, since nobody can tell whether it is due | Goes on |
| A project | Nothing of it is copied. Its owner can't open its page | Goes on. It still lends its owner its backup limit |

- **It is said.** An alert `unreadable` to the operator, with the project and, if known, the item. On the owner's page `unreadable` has the kind (`disk`, `database`, `files`, or `unknown`), and the thing isn't listed as copied, nor as never copied.
- **Nothing is deleted for it.** Deleting a project or a thing goes ahead, and the item is queued, but its retire note waits until the row can be read, and goes only if the thing is really gone. Until then its copies stay, and the operator is told, by the log once per start of the server. The queue keeps which incarnation of the project it went with, so a row that doesn't say isn't held against whoever has the name next. A copy whose row can't be read is never taken for "no copy".
- **Nothing is billed for it, or given away, unseen.** What the disk's copies cost is unknown then, not zero, and the operator is told. Backups can't be turned on a second time meanwhile.
- **All or nothing** stay the restores, whose operator must know what isn't seen.

## The keeper's check

The host decrypts and decompresses the image into a sparse file, never longer than its record says, and only if there is room for all of it. It never looks inside.
In the throwaway microVM (`crates/jkbase-copycheck/src/disk.rs`), on that scratch copy:

1. The first superblock must be there, with a right checksum: `e2fsck` would quietly take a backup of it, and a mount wouldn't.
2. `e2fsck -E journal_only -p`, as a real mount would do. A copy like this normally has a journal to replay.
3. `e2fsck -fn`. Clean is good; anything it would repair is bad.
4. Mount read-only and list the root.

**The exit codes aren't enough for the journal.** With a damaged one, `e2fsck` makes a new journal (exit 1) or gives up half-way (exit 0, and only its output says so), and step 3 then finds
the rest clean. So exit 1 in step 2 is bad, and so are the few fixed phrases it has for a journal it gave up on. A replay, and files deleted while still open, exit 0. **What neither shows:** a journal whose newest
entries are wiped out looks the same as one that ended there, to `e2fsck` and to the kernel. The SHA-256 in the record rules out that it happened to the copy.

**Known limit: a noted error and a file deleted while open, together, are bad.** Each alone is good. But once the kernel has noted an error in the superblock, `e2fsck` no longer goes by the list of files
that were deleted while still open, and what they hold is then left to repair. The data in such a copy could be restored all the same. We keep the stricter answer: it errs on the safe side,
as the last good copy stays. An app that always holds a deleted file open gets no new good copy from then on, until its file system is repaired.

**Each `e2fsck` gets a third of the VM's time** (`fsck_limit`), as some damage hangs it for good. One that is ended for it says nothing about the copy.

Out of time, memory or space, `e2fsck` failing, a feature it doesn't know and a scratch drive that can't be read are `CouldNotTell`, never bad. The first copy is checked, then one a week, as designed for disks.

**A bad copy may mean a bad live disk, or only a bad copy.** If the live filesystem is damaged, every copy fails, and the last good one is kept however old it is. A copy lost or altered at the provider is bad too, with the disk
as sound as ever, and the verdict doesn't say which it was. So the owner is told, in fixed words true of both (`BAD_DISK_COPY`), that the newest copy can't be used, that the last good one is kept, and that the disk itself may be damaged if this goes on.
The check's reason comes from a VM that read the tenant's bytes, and only we see it: it tells us which. We don't open the tenant's own
databases: the check promises a sound filesystem as it was at one moment, no more.

## Restoring

### One app

`jkbase backup disk restore <copy>`, by the project's owner, typed confirmation. The newest good copy is suggested.

1. **Fetch first, app still running.** Decrypt and verify into `disk-restore/<id>/new.img`, a sparse file on the same filesystem but **outside `data-disks/`**, where a server's boot sweep, an older one's too, deletes files it doesn't know. `fsync` the file and its directory.
   Refuse if it doesn't fit on the server.
2. **Take the VM's lock and keep it until the app has booted.** A request that arrives meanwhile waits and can't wake the app on the old disk. Stop the app, cancel any copy, and **delete its memory snapshot**: resuming old memory on another disk would corrupt it.
3. Write an intent file beside `new.img`: the project's generation and the new image's inode number. `fsync`.
4. **Exchange the two files in one step** (`renameat2` with `RENAME_EXCHANGE`), and `fsync` both directories. The live name exists at every moment, so nothing ever formats an empty disk in its place, and the old disk is never overwritten.
5. Rename the old disk to `replaced-<time>.img`, delete the intent file, cold-boot. The guest replays its journal and grows the filesystem if the disk has grown since.
6. If it doesn't start, or the owner says `undo`, exchange back the same way.

**After a crash**, a server that finds an intent file looks at the live image's inode. It is the new one: the exchange happened, so do step 5. It isn't: nothing happened, so drop the intent and report that the restore must be asked for again. **It never exchanges at boot**, as an older
server may have run the app on the old disk since. An older server ignores `disk-restore/` and boots whichever disk has the live name, whole either way.

The app is down for steps 2 to 5: a stop, a rename and a boot. The replaced disk is kept for 7 days. `disk-restore/<id>/` is deleted with the project, and at boot if the project is gone or its generation is another, so a reused id never meets a former tenant's disk. `owner.json` in it says the generation, written before the first disk is kept; a disk without a record that can be read is neither deleted nor offered to anybody. The app's *code* isn't
rolled back, so the command names the deploy that was live when the copy was taken.

### The whole server

[restore-control.md](restore-control.md) first. Then `restore-disk` (runbook: its "Disks" section), like `restore-db`: server stopped, choose the newest good copy per disk, check the total size, place each image, report what is missing. Memory snapshots died with the old server, so every app cold-boots.
An existing disk is replaced only with `--replace` and kept beside. A VM of the project that still runs on it is ended first, and no other: only once the copy is fetched and checked, and only if nobody else has the disk. Devices that a cut-off copy left are for the server's next start to remove, so then the command refuses. A former project's copy goes to nobody. A mark beside the placed disk says which copy it is, and holds only for that very file: it is how `restore-db` knows.
With `--mail` it does the same for the disks of mail servers, but the mark is in the disk's own `.mbx` file, comes before the disk, and keeps it from
booting until the steps after a restore are done ([managed-mailboxes-design.md](managed-mailboxes-design.md) §7).
A project that didn't opt in gets an empty disk and is listed.

### Apps whose managed database is on the same disk

- **The disk copy already holds the database, frozen at the same moment as the files.** Restoring the disk restores both, in step. The database's own nightly copy is **not** applied on top.
- `restore-disk` therefore runs before `restore-db`, and `restore-db` passes over a database that came back with its disk, and says so. Its copy stays available if the engine won't open.
  Surely, that is: the mark holds, the database shares the app's disk, the copy isn't known to be bad, and that database was the last one begun when it was taken. In any doubt the backup is placed, which changes nothing by itself.
- Restoring only the database afterwards is allowed, with a warning that gives both times.
- **A dedicated database is on another VM's disk**, so the two copies are never from the same moment. We take the disk copy right after the database's in the same turn, and the restore suggests the pair closest in time and shows the gap.
- Without disk backups, the database comes back alone, as today.

## What the tenant sees

`jkbase backup` and the console: on or off, last good copy, last attempt and why it failed, bytes in use, this month's estimate. A disk that isn't backed up is named as such, as now. And in plain words:

- Each copy is the whole disk at one moment, **as after a power cut**. SQLite and other databases recover from that; an app that writes files without care might not.
- The app pauses twice each night, usually for some milliseconds, never for over half a second.
- A disk with more than 27 GB in use can't be backed up. "In use" is every block ever written: the guest's disk has no discard, so deleting files frees none. `[volumes] size` allows disks larger than that.
- Normally up to a day's changes can be lost. If copies fail it is more: two days' when it is one night's, and as long as it lasts when it goes on, which the backup's state then says. Deleted files can stay in copies.
- Never the keeper's raw reason text, which may quote other bytes.

**The last attempt** is kept on the disk's item when the disk lane ends one (`DiskAttempt`: when, and if it failed why), so it outlives a restart and goes with the item when backups are turned off. The reason is one of a few fixed words, never an error's own text, which can name paths and devices: no room, too big, too slow to read, disk in use (being started, stopped or deployed, too), couldn't be read, couldn't be sent, the app didn't answer after its disk was moved, the disk took too long to answer, or the server couldn't make the copy. **"Couldn't be read" is said only if the disk was at fault**: a freeze that failed, or a snapshot that ended under its reader, is the server's. A client that doesn't know a word shows the last of these. A copy that was called off, or found nothing to do, is no attempt; one that works clears the reason. Keeping it is a single write after the copy is over: if it fails, that is logged and nothing else changes. Older servers send no attempt, older clients ignore it, and an older server's rewrite of the item drops it.

## What the first version needs now

**Nothing in the format.** `ItemKind::Disk` exists, `CopyRecord::validate` accepts a disk as exactly one `Main` file, uploads above the single-file limit go in parts, and the keeper's report names records, not kinds. An 8 GB image fits all of it. The keeper holds
to two rules that this rests on (tests: `crates/jkbase-keeper/src/run_tests.rs`):

1. **A disk copy it can't check is `CouldNotTell`**, not good and not bad.
2. **A record it can't read or doesn't understand stops all deletion.** Otherwise a later record format, met by an older keeper, would leave its files looking unnamed, and they would be deleted once their locks ran out.

If changed blocks ever come, the keeper is upgraded before the server.

## Order of work

Each PR gets the adversarial review that isolation changes get.

| PR | What | Needs |
|---|---|---|
| 1 | **The per-VM lock** around wake, cold boot, self-fence, hibernate, stop, deploy, delete and growing. Wakes in their own task, attach waits for the last loop. Sync before hibernation. No dm yet | – |
| 2 | **The two moves**: devices, names and table checks, **the condition and its watch** with a test for each way to break it, push and empty, budget and watchdog, cancel, hibernate and wake during a copy, recovery at boot, sweep. A test that kills the server at every step, with this and the previous version starting after. **Passes the [limits](#what-was-measured) on production's disks** | 1 |
| 3 | **The setting**, catalogue item, usage figures, API, CLI, console | – |
| 4 | **The copy job**: owner turns, read cap, space check, seal, record, retire. Off unless the setting is on | 2, 3 |
| 5 | **The keeper's disk check** (built) | the keeper and its microVM |
| 6 | **Restore one app**: fetch, intent, exchange, undo. A test that kills the server at every step | 1, 4 |
| 7 | **`restore-disk`** for a lost server, runbook, one full rehearsal | 4 |

**Written:** 1 to 5, and 7, whose rehearsal on real devices has passed (`jkbase-server/src/restore_disk/onbox.rs`): a running app's disk, copied, put onto an empty machine, and booted. It leaves open whether a managed database's engine opens on such a disk. The limits on production's disks are still to be passed.

PRs 1 and 3 can start at once. PR 5 needs no other PR here. **Turn it on after 4, 5 and 7**: a backup nobody has restored isn't one yet. **And only once the bucket has its
[rule for unfinished uploads](cold-storage-tier-design.md#setting-up-a-backup-bucket)**, read back with the owner's key: the server can't check it, and without it [parts of uploads given up](#unfinished-uploads) stay for good. PR 6 can follow: until it lands, restoring one app
means `restore-disk` for that project alone, with jkbase-server stopped.

## Decisions for the owner

1. **Two short pauses a night for opted-in apps**, usually milliseconds, each cut off at half a second. Recommended: yes. Without a pause, copies lose confirmed data.
2. **The price.** One copy costs about $0.14 per GB in use a month, two would cost $0.29. **Decided (2026-12-26): $0.30 per GB in use a month**, which covers a second copy later.
3. **Turning disk backups off deletes the copies after about 30 days**, the last good one too. **Decided (2026-12-26): yes**, stated when turning it off. Keeping them would mean storing data nobody pays for.
4. **A replaced disk is kept for 7 days after a restore**, not counted against the tenant's quota, one per app. Recommended: yes.
