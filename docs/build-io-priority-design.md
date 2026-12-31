# Builds yield the disk to tenants

> **Status (2026-12-31):** live since 2026-12-15 (builds and operator work are capped with `io.max`).

Status: implemented (`crates/jkbase-server/src/disk_io_priority.rs`, `crates/jkbase-common/src/disk_limits.rs`, `crates/jkbase-orch/src/host_io.rs`,
`tools/join-ops-cgroup.sh`). Date: 2026-12-14; revised 2026-12-15 from iocost to an `io.max` cap
after the md bitmap finding (§3.2).

## 1. Problem

Prod runs every tenant VM and every build on one host with spinning disks. On 2026-12-14/15, heavy
writes stalled tenants' reads twice: a penneyknightly.com image took 13 s to its first byte (normally
0.2 s) while a build and the deploy's release compile ran, and a warm build took 33 s instead of
~10 s after a toolchain rebake. All tenants are untrusted, so the fix must also hold when a build
*tries* to hog the disk.

## 2. What prod looks like (read-only, 2026-12-14)

- **Disks:** two HGST HUS726040AL (4 TB, 7200 rpm) in md RAID1 **with an internal write-intent
  bitmap** (`md3`, 9:3, and `md2` both). `md3` holds `/`, so tenant data,
  `/var/jkbase/{builds,buildcache,toolchains}` and the OS share the same two spindles. NCQ depth 32,
  `nr_requests` 64.
- **Scheduler:** `mq-deadline` on `sda`/`sdb` (`md3` is bio-based and has none).
- **Kernel:** 6.8.0-124 (Ubuntu). `CONFIG_BLK_CGROUP_IOCOST=y`, `CONFIG_BFQ_GROUP_IOSCHED=y`,
  `CONFIG_BLK_DEV_THROTTLING=y`, **`CONFIG_BLK_CGROUP_IOLATENCY` not set** (no `io.latency`).
- **cgroups:** the root delegates `cpuset cpu io memory pids`, so `jkbase-build` and `jkbase-runtime`
  (both root children) have `io.weight`/`io.max`/`io.prio.class`, but iocost is off
  (`io.cost.qos` empty) and nothing sets a weight. Both delegate only `cpu memory pids` to their
  leaves, so every build VM and every tenant VM is charged to its parent's io group.
  `jkbase.service` runs in `system.slice` with no IO settings.
- **Who does the bulk I/O:** build VMs (`jkbase-build/<id>`); the server's own build subprocesses
  (`fallocate`/`mkfs.ext4` for build drives, `mkfs.ext4 -d` packing the tenant's source, `cp` of the
  compile cache, `debugfs` dumps of output, function precompile), which ran in `jkbase.service`;
  and operator jobs over SSH in `user.slice`: `deploy-server.sh`'s `cargo build --release` and
  `rebake-toolchains.sh`.

So nothing told the disk that a build is less urgent than a tenant: `io.weight` means nothing to
mq-deadline, and the controller that would read it was off.

## 3. Options, measured

### 3.1 First round: read probe, RAID1 without a bitmap

Emulated prod disk on the dev box: md RAID1 over two `null_blk` devices (memory-backed,
`rotational=1`, queue depth 1, 4 ms per request, 150 MB/s cap, mq-deadline), ext4 on top, real
`jkbase-build` / `jkbase-runtime` cgroups on the real kernel (7.0). `null_blk` has no seek penalty,
so absolute stalls are far smaller than on prod's HDDs; the comparison between options is the point.

- **Tenant probe** (in `jkbase-runtime/_bench`): every 200 ms, read one cold 256 KiB file
  (dropped from the page cache first): a tenant VM serving an uncached image.
- **Build load** (in `jkbase-build/_bench`), fio for 55 s: buffered sequential 1 MiB writes,
  buffered 4 KiB random writes, and 16-deep direct 16 KiB random reads (toolchain images).
  **Hostile build:** the same jobs ×4 (12 queues).
- Idle disk: probe p50 4.7 ms, p99 7.5 ms, max 7.6 ms.

Tenant read latency, ms (p50 / p95 / p99 / max), and the build's write throughput:

| Config | Build | Hostile build |
|---|---|---|
| **Before** (mq-deadline, no iocost) | 9.0 / 48.8 / 93.1 / 132.9 · 64 MiB/s<br>8.4 / 53.1 / 70.7 / 78.6<br>14.9 / 66.4 / 132.8 / 305.4 | 22.0 / 41.5 / 57.2 / 67.6 · 62 MiB/s<br>22.6 / 52.6 / 75.7 / 84.2 |
| `io.prio.class=idle` on builds | 9.3 / 52.2 / 88.3 / 121.4 | — |
| bfq, `io.bfq.weight` 100 | 6.7 / 12.2 / 22.7 / 29.2 · 92 MiB/s | 7.5 / 43.0 / 81.5 / 99.7 |
| bfq, `io.bfq.weight` 10 | 6.9 / 9.8 / 16.8 / 20.7 · 90 MiB/s | 7.2 / 38.2 / **106.9 / 122.7** |
| bfq w10, `timeout_sync` 25 ms | — | 7.1 / 68.0 / 131.7 / 159.5 |
| bfq + iocost, weight 10 | 5.1 / 15.3 / 24.2 / 26.8 | 5.5 / 16.6 / 33.6 / 66.6<br>4.7 / 14.1 / 17.5 / 35.5 |
| iocost, `io.weight` 10 (first choice) | 4.5 / 22.4 / 25.4 / 38.3 · 50 MiB/s<br>4.4 / 19.0 / 23.9 / 39.6 · 47 MiB/s | 4.4 / 19.0 / 41.4 / 47.5 · 51 MiB/s<br>4.2 / 15.4 / 23.2 / 35.7 · 48 MiB/s |
| iocost, ops writer in `jkbase-ops` | 5.6 / 21.6 / 24.6 / 26.6 | — |

What the runs say:

- **`io.latency`** would be the textbook protection, but prod's kernel doesn't have it.
- **`io.prio.class=idle`** made no difference: mq-deadline only reorders what's queued in the
  scheduler, not what's already at the device.
- **bfq** is the best for a well-behaved build, but a build spread across many queues gets a
  *worse* tail than mq-deadline, and the group weight barely changes it. bfq schedules queues, and
  hostile queues in service hold the device. It fails the threat model on its own.
- **iocost** throttles at submission, by cgroup, with a cost model that charges random I/O far more
  than sequential. It cuts the tail ~3× for both the normal and the hostile build, and the hostile
  build gets no more than the normal one. bfq underneath adds nothing clear and is one more host
  change, so mq-deadline stays.
- **`io.max`** caps were not run in this round: a fixed cap wastes the disk when tenants are
  idle. §3.2 changed that.
- The cost: while tenants read, builds write slower (64 → ~49 MiB/s here). When tenants are idle,
  builds get the whole disk (iocost is work-conserving).

Attribution checks on the same setup (they hold for §3.2 too): build writeback through md showed up in `jkbase-build`'s
`io.stat` on *both* member disks (md RAID1 clones keep the issuer's cgroup; cgroup writeback
charges the dirtier), and a real on-box build (`full_fanout_builds_all_targets`) charged its
VM's reads to `jkbase-build`.

### 3.2 Second round: prod has a write-intent bitmap

The first emulated array had no bitmap; prod's does. With a bitmap, md RAID1 doesn't submit a write
to the members from the writer's thread: it plugs the bio and hands it to the array's single
`raid1d` kernel thread, which writes the bitmap and then submits to `sda`/`sdb`. The bio keeps the
build's cgroup, so iocost on the members charges it to the build and puts **`raid1d` to sleep** on
the build's small budget. Every tenant and host write queued behind it in `raid1d` waits too: a
priority inversion. iocost can't be put on `md3` itself instead: md is bio-based, and enabling it
there fails with `EOPNOTSUPP` (checked on 7.0; 6.8 is the same).

The probe now adds a **tenant fsync** (16 KiB append + `fdatasync` every 200 ms, in
`jkbase-runtime/_bench`: a host redb commit or a journald flush) beside the cold read. Same loads,
ms (p50 / p95 / p99 / max):

| Array | Config | Build | Tenant read | Tenant fsync |
|---|---|---|---|---|
| bitmap | before | normal | 11.5 / 117 / 160 / 1066 | 128 / 381 / 626 / 1241 |
| bitmap | before | hostile | 20.1 / 60.4 / 114 / 260 | 296 / 483 / 1060 / 1060 |
| bitmap | iocost w10 | normal | 6.1 / 26.6 / 45.8 / 235 | 25 / 182 / 917 / 1943 |
| bitmap | iocost w10 | hostile | 5.9 / 27.1 / 43.9 / 64.7 | 21 / 197 / **4531 / 4940** |
| bitmap | **`io.max` on md (chosen)** | normal | 7.3 / 16.8 / 23.8 / 25.5 | 32 / 68 / 313 / 845 |
| bitmap | **`io.max` on md (chosen)** | hostile | 7.9 / 17.2 / 23.5 / 29.5 | 32 / 64 / 436 / 1596 |
| no bitmap | before | hostile | 19.8 / 98.6 / 627 / 843 | 274 / 845 / 1261 / 1261 |
| no bitmap | iocost w10 | hostile | 5.0 / 38 / 68 / 120 | 20 / 176 / 328 / 494 |

`io.max` here is 60 MiB/s and 120 IOPS each way on the md device, on `jkbase-build`.

- **iocost on a bitmap array** fixes reads but makes the fsync tail ~4× worse under a hostile build:
  the `raid1d` inversion. Without a bitmap it is good, but removing prod's bitmap means a full 4 TB
  resync after any crash instead of seconds, so that was not taken.
- **`io.max` on the md device** is blk-throttle, which works on bio-based devices. It holds the
  build's bios in the throttle queue at submission to md, before md or `raid1d` sees them, so
  nothing of anyone else's queues behind a held build bio. It beats today at every percentile up to
  p99 for reads and fsync; the fsync max (one sample in ~200) is about where it was.
- The cost is the one §3.1 noted: a cap isn't work-conserving, so builds are held to it on an idle
  disk too. Hence both caps are flags.

### 3.3 Build vs build: one throttle group or one per build

A cap on an undelegated `jkbase-build` makes the whole subtree one blk-throttle group, and a group
holds its bios in one FIFO per direction. A second, single-disk emulation (rotational null_blk,
queue depth 1, 4 ms per request, ext4) tested that: `jkbase-build` capped at 60 MiB/s and 120 IOPS,
one leaf flooding 4 KiB buffered random writes to a 512 MiB file for 45 s, and a second build leaf
doing a 16 KiB append + `fdatasync` every 200 ms for 30 s. ms (p50 / p95 / p99 / max), fsyncs done:

| Config | Second build's fsync | Done |
|---|---|---|
| No cap (today) | 135 / 609 / 1004 / 1004<br>102 / 599 / 733 / 733 | 72<br>74 |
| Cap, `io` not delegated | 39 803 (every one) ×2 runs | 2 |
| **Cap, `io` delegated (chosen)** | 101 / 936 / 5973 / 5973<br>101 / 860 / 6476 / 6476 (with its own 32 MiB write too) | 68<br>57 |

- Undelegated, the second build waits behind the flood's whole backlog: 40 s per fsync, which
  would time builds out. Delegated, it is served round-robin and its median is today's.
- Its tail is worse than today's (p99 ~6 s against ~1 s), because two builds now share 120 IOPS
  instead of the whole disk. That's the cost of capping builds at all, and the flood only takes
  its share.
- The flood's dirty backlog (~1.4 GB here, bounded by its memory cgroup's dirty limit) drains
  slowly at the cap. Its 4 KiB random writes drain at an HDD's random-write rate without a cap,
  too.

## 4. Design

At startup (`boot/builds.rs`, after the build cgroup is provisioned, before any build is admitted),
`disk_io_priority::provision_host`:

1. Resolves the data dir's block device: `stat(data_dir).st_dev` → `/sys/dev/block/M:m`. The cap
   goes on that device, or on its disk if it is a partition (blk-throttle refuses partitions). On
   prod that is **`md3` (9:3) itself, never `sda`/`sdb`**: a cap on the members would throttle
   `raid1d` again. It also follows `slaves/` (md, dm) down and partitions up (bounded depth) to the
   whole disks, and caps only if one is **rotational**. SSD/NVMe hosts (and dev boxes) are left
   alone.
2. Writes `"<maj:min> rbps=B wbps=B riops=N wiops=N"` to `io.max` on `jkbase-build` and
   `jkbase-ops`, then reads it back. Defaults: **60 MiB/s and 120 IOPS** each way
   (`--build-io-max-mibps`, `--build-io-max-iops`; 0 lifts one). blk-throttle is hierarchical, so
   the parent's cap bounds the whole build subtree whatever it spreads across. With both caps 0 a
   cap an earlier start left is cleared (`max`), so the flags also back it out; a cap of ours
   left on another device (the data dir moved) is cleared either way. Tenants
   (`jkbase-runtime`) and the service stay uncapped. A data dir with no block device (btrfs,
   ZFS, overlayfs: an anonymous `st_dev`) can't be capped, and says so at WARN.
3. Delegates `io` below `jkbase-build` (`+io` in its `cgroup.subtree_control`), so each build VM
   and each build's host-work leaf (item 5) is its own throttle group. Undelegated, the whole subtree is one group, and
   blk-throttle holds a group's bios in one FIFO per direction: a hostile build's dirty backlog,
   draining at the cap, would hold every other build's writes (and the host's `mkfs`/`cp`/`fsync`
   for them) behind it, for minutes at 120 IOPS of 4 KiB writes. With children, the parent's cap
   still bounds the total, and it dispatches from its children round-robin (§3.3). If the
   delegation is refused, the cap stays (tenants come first) and the failure is logged. Only a
   parent the cap was written to is delegated (not on an SSD host, nor when the cap write
   failed). Delegation is never undone: a later start that lifts the cap leaves `+io` in place,
   which is harmless, since an uncapped parent's children with empty `io.max` limit nothing.
4. Creates `jkbase-ops` (root level), for operator jobs. `tools/join-ops-cgroup.sh`, sourced by
   `deploy-server.sh` (after the pull) and `rebake-toolchains.sh`, moves the job's shell into it
   with `sudo`. It is deliberately *not* under `jkbase-build`, whose every leaf the build reaper
   kills on each server start and stop (that would kill the deploy that restarted the server). It
   has its own cap, so builds and ops together can use up to twice it. The cap covers reads too,
   so a deploy compile with a cold cargo cache, or a rebake, is slower than before.
5. When the build cap is in force, points `jkbase_orch::host_io` at `jkbase-build`, under which
   **each build target gets its own host-work leaf**, `jkbase-build/_host-<vm id>-<n>`: a
   `host_io::BuildIo`, made in `vm_build` right after the VM id and threaded to every host
   subprocess done for that build (`du` + `mkfs.ext4 -d` of the source image, `truncate` +
   `mkfs.ext4` of a fresh cache image, `fallocate` + `mkfs.ext4` of its drives, the seal-time
   `cp` of its cache, every `debugfs` of its output, the function precompile). Each command's
   `pre_exec` writes `0` to the leaf's `cgroup.procs` (open/write/close only, async-signal-safe)
   before exec. Fail-closed: a leaf that can't be created fails the build, and a child that can't
   join doesn't run. The `_` prefix can't collide with a build id (`[A-Za-z0-9-]`), and `<n>` (a
   per-process counter) keeps two targets whose names truncate alike apart. Creating build images
   from the build's leaf also makes the build cgroup their page-cache owner from the first write.
   Helpers that also serve tenants (`debugfs` reading a layer list on wake or GC, the metadata
   image `mkfs` for a deploy or a DB VM) take `IoClass::Service` and stay at the service's
   priority: they must not wait behind a build's cap, nor fail while the reaper is clearing the
   build cgroup.

   Per build, and a *sibling* of the VM leaves, because blk-throttle queues an over-cap bio at
   the capped ancestor in a FIFO per **direct** child the bio climbed through, and round-robins
   only between those. One shared `_host` leaf put build B's drive `fallocate`/`mkfs` behind
   build A's seal-time `cp` of a cache image (up to 4 GiB) or its output dump, draining at
   `_host`'s share of the cap, before B's VM even booted. Nesting per-build leaves under an
   uncapped `_host` does not help: `_host` passes the bios up unthrottled, and at the parent they
   share `_host`'s one FIFO again. Measured on this box (parent capped at 4 MiB/s writes, 16
   O_DIRECT 1 MiB writers in one leaf, a 4 KiB O_DIRECT write from another): the victim took
   3.8 s when both leaves were under a shared uncapped child, 21–32 ms when they were siblings.

Lifecycle: a build's leaf is removed when the last holder of its `BuildIo` drops (the target's
build has returned, on every path, and any `spawn_blocking` helper still holding a clone has
finished); a `cp` killed on drop that is still exiting is waited out off-thread for up to 10 s.
A leaf left behind (a crash, an unkillable straggler) is under the build parent, so the reaper
kills what is in it at the next start or stop, as systemd's kill-on-stop did when these children
were in the service cgroup, and removes idle ones quietly. The parent itself never holds a
process (cgroup v2's no-internal-process rule for a delegating parent).

Two side effects of a leaf per target. The leaves inherit `+memory`, so page cache a `cp` or dump
charged to one pins that removed leaf's memory cgroup as a dying cgroup until the cache is
reclaimed; the VM leaves already do the same, and this doubles it. And dirty data still unwritten
when a leaf is removed moves to the nearest live ancestor, `jkbase-build`: it stays under the cap,
in the parent's own queue, which is served in turn with the leaves.

Everything is best-effort and logged, like the build cgroup: a host that refuses runs as before.

## 5. Can a hostile build escape?

- **Change its cap or cgroup:** the VMM is jailed (chroot, unprivileged uid, no cgroupfs), and the
  jailer places it in `jkbase-build/<id>` before exec. Its leaf has `io.*` files (io is delegated
  to the leaves), but only root can write them, and a leaf's own `io.max` can only lower its
  limit: blk-throttle applies every ancestor's cap too.
- **Spread out:** more vCPUs, queues, drives or concurrent builds are all under the parent's cap
  (the hostile rows in §3.2).
- **Starve the other builds:** each build is its own throttle group, served round-robin under the
  parent's cap, so a flood only delays its own bios (§3.3). That includes the host's work for it:
  each build's helpers have their own group too, so another build's drive formatting or output
  dump never queues behind its cache copy (§4 item 5). A build with more targets has more groups,
  as it has more VMs; the job's VM-slot pool (a target holds a slot for its whole build) bounds
  both.
- **Get the host to do its I/O:** the host's build subprocesses run in that build's own
  `_host-…` leaf, under the cap. Some reads still happen in the server process, at the service's
  priority: hashing collected layers (read right after `debugfs` wrote them, so mostly page
  cache), the layer cache's extent hash of a warm-cache image (up to its allocated size), and
  writing manifests. These predate this design and are bounded by the output and cache quotas,
  but are not capped.
- **Push I/O to the root cgroup** (unthrottled): journal commits (`jbd2`) and flushes. A guest can't
  force host flushes: build drives use Firecracker's default `cache_type` (`Unsafe`), so guest
  flushes are acknowledged without an `fsync`.
- **Make others wait behind its held bios:** blk-throttle holds them before md, not in `raid1d` or
  a device queue, so only the build waits. The one coupling left is ext4's ordered mode: a host
  fsync's journal commit can wait for a build's dirty data in the same transaction, which is
  likely the fsync max in §3.2.
- **Shared page cache:** a cache miss is charged to whoever reads, so a build's reads of shared
  toolchain images are charged to the build.
- **Writeback ownership lag:** an inode first dirtied by the service and later by a build is
  charged to the service until cgroup writeback's ownership switch catches up. That lets a little
  build I/O through uncapped for a while; it's bounded, and creating build images from the build's
  own leaf covers the main cases.

## 6. Deploy and rollback

- **Deploy:** the new server binary only (`tools/deploy-server.sh`). No reboot, no flags, no host
  config: the server writes the caps at startup, every start. The first deploy's own compile is
  still uncapped (the old server hasn't created `jkbase-ops`); later deploys and rebakes are capped.
- **Check:** `cat /sys/fs/cgroup/jkbase-build/io.max` and `…/jkbase-ops/io.max` show
  `9:3 rbps=62914560 wbps=62914560 riops=120 wiops=120`; the boot log line
  `disk I/O priority provisioned` has `device: Some("9:3")`, `rotational: ["sda", "sdb"]` and
  `capped: ["jkbase-build", "jkbase-ops"]`.
- **Tune or roll back:** `echo "9:3 rbps=max wbps=max riops=max wiops=max" >
  /sys/fs/cgroup/jkbase-build/io.max` (and `jkbase-ops`) lifts it at once; start the server with
  `--build-io-max-mibps 0 --build-io-max-iops 0` to keep it off across restarts, or with other
  values to retune.

## 7. Not covered here

- **Tenant vs tenant:** `io` isn't delegated within `jkbase-runtime`, so one tenant's VM can still
  out-read another. Delegating it would give each tenant an equal share. That's a separate change.
- **Cap sizing on prod:** 60 MiB/s and 120 IOPS were sized on the emulation (~250 IOPS of capacity);
  a 7200 rpm disk does ~150–200 random IOPS, with RAID1 reads spread over two. Prod numbers after the
  deploy (tenants' first-byte times during a build, the build's own times) say whether to move them.
- **SSD/NVMe hosts** get no cap. Revisit if prod gains flash.
- **Toolchain re-hash** (Overboard `cmxnvkqmn`) runs in the server process and isn't moved by this.
