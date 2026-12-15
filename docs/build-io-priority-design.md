# Builds yield the disk to tenants

Status: implemented (`crates/jkbase-server/src/disk_io_priority.rs`, `crates/jkbase-orch/src/host_io.rs`,
`tools/join-ops-cgroup.sh`). Date: 2026-12-14.

## 1. Problem

Prod runs every tenant VM and every build on one host with spinning disks. On 2026-12-14/15, heavy
writes stalled tenants' reads twice: a penneyknightly.com image took 13 s to its first byte (normally
0.2 s) while a build and the deploy's release compile ran, and a warm build took 33 s instead of
~10 s after a toolchain rebake. All tenants are untrusted, so the fix must also hold when a build
*tries* to hog the disk.

## 2. What prod looks like (read-only, 2026-12-14)

- **Disks:** two HGST HUS726040AL (4 TB, 7200 rpm) in md RAID1. `md3` holds `/`, so tenant data,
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
| **iocost, `io.weight` 10 (chosen)** | 4.5 / 22.4 / 25.4 / 38.3 · 50 MiB/s<br>4.4 / 19.0 / 23.9 / 39.6 · 47 MiB/s | 4.4 / 19.0 / 41.4 / 47.5 · 51 MiB/s<br>4.2 / 15.4 / 23.2 / 35.7 · 48 MiB/s |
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
- **`io.max`** caps were not run: a fixed cap wastes the disk when tenants are idle, and on a
  disk whose capacity swings ~100× between sequential and random I/O there's no cap that is both
  safe and useful.
- The cost: while tenants read, builds write slower (64 → ~49 MiB/s here). When tenants are idle,
  builds get the whole disk (iocost is work-conserving).

Attribution checks on the same setup: build writeback through md showed up in `jkbase-build`'s
`io.stat` on *both* member disks (md RAID1 clones keep the issuer's cgroup; cgroup writeback
charges the dirtier), and a real on-box build (`full_fanout_builds_all_targets`) charged its
VM's reads to `jkbase-build`.

## 4. Design

At startup (`boot/builds.rs`, after the build cgroup is provisioned, before any build is admitted),
`disk_io_priority::provision_host`:

1. Resolves the whole disks under the data dir's filesystem: `stat(data_dir).st_dev` →
   `/sys/dev/block/M:m`, following `slaves/` (md, dm) down and partitions up (bounded depth). On
   prod: `md3` → `sda3`, `sdb3` → `sda`, `sdb`.
2. For each **rotational** disk, writes `"<maj:min> enable=1"` to the root's `io.cost.qos` unless it
   is already enabled, then reads it back. Only `enable` is written: the kernel's built-in model and
   QoS for HDDs apply (`ctrl=auto`), and an operator's own `ctrl=user` parameters survive.
   SSD/NVMe are left alone (they don't stall like this, and dev boxes stay untouched).
3. Sets `io.weight` to **10** on `jkbase-build` and `jkbase-ops` (everything else keeps 100).
   Weights are hierarchical, so the parent's weight bounds the whole build subtree whatever it
   spreads across.
4. Creates `jkbase-ops` (root level), for operator jobs. `tools/join-ops-cgroup.sh`, sourced by
   `deploy-server.sh` (after the pull) and `rebake-toolchains.sh`, moves the job's shell into it
   with `sudo`. It is deliberately *not* under `jkbase-build`, whose every leaf the build reaper
   kills on each server start and stop (that would kill the deploy that restarted the server).
5. Points `jkbase_orch::host_io` at `jkbase-build/_host`. Every host subprocess done for a build
   (`fallocate`, `truncate`, `mkfs.ext4`, `du`, `debugfs`, `cp`, function precompile) is built with
   `host_io::command`/`tokio_command`, whose `pre_exec` writes `0` to the leaf's `cgroup.procs`
   (open/write/close only, async-signal-safe) before exec. Fail-closed: a child that can't join
   doesn't run. The leaf name can't collide with a build id (`[A-Za-z0-9-]`). Creating build images
   from this leaf also makes the build cgroup their page-cache owner from the first write, so a VM's
   writeback to them isn't charged to the service while the kernel would otherwise still be
   deciding whose inode it is.

Lifecycle: `_host` is under the build parent, so the reaper kills a child left mid-run at the
next start or stop, as systemd's kill-on-stop did when these children were in the service cgroup.
The leaf is recreated on the next spawn after the reaper removes it.

Everything is best-effort and logged, like the build cgroup: a host that refuses runs as before.

## 5. Can a hostile build escape?

- **Change its weight or cgroup:** the VMM is jailed (chroot, unprivileged uid, no cgroupfs), the
  jailer places it in `jkbase-build/<id>` before exec, and leaves have no `io.weight`/`io.max`
  files (`io` isn't delegated below `jkbase-build`, so they share its group).
- **Spread out:** more vCPUs, queues, drives or concurrent builds all land in the same io group,
  bounded by the parent's weight (the hostile row in §3).
- **Get the host to do its I/O:** the host's build subprocesses run in `_host`. What's left in the
  server process itself is small and bounded: hashing collected layers (read right after `debugfs`
  wrote them, so mostly page cache) and writing manifests, all capped by the output quotas.
- **Push I/O to the root cgroup** (unthrottled): journal commits (`jbd2`) and flushes. A guest can't
  force host flushes: build drives use Firecracker's default `cache_type` (`Unsafe`), so guest
  flushes are acknowledged without an `fsync`.
- **Shared page cache:** a cache miss is charged to whoever reads, so a build's reads of shared
  toolchain images are charged to the build.

## 6. Deploy and rollback

- **Deploy:** the new server binary only (`tools/deploy-server.sh`). No reboot, no manual host
  config: the server enables iocost and sets the weights at startup, every start. The first deploy's
  own compile still runs at the default weight (the old server hasn't created `jkbase-ops`); later
  deploys and rebakes are contained.
- **Check:** `cat /sys/fs/cgroup/io.cost.qos` shows `8:0 enable=1 …` and `8:16 enable=1 …`;
  `cat /sys/fs/cgroup/jkbase-build/io.weight` shows `default 10`; the boot log line
  `disk I/O priority provisioned` lists `iocost: ["sda", "sdb"]`.
- **Rollback:** `echo "8:0 enable=0" > /sys/fs/cgroup/io.cost.qos` (and `8:16`) takes effect at
  once; start the server with `--no-io-cost` to keep it off across restarts.

## 7. Not covered here

- **Tenant vs tenant:** `io` isn't delegated within `jkbase-runtime`, so one tenant's VM can still
  out-read another. Delegating it would give each tenant an equal share. That's a separate change.
- **QoS tuning:** `ctrl=auto` sets no latency targets. Prod numbers after the deploy (iocost's
  `cost.vrate` in `io.stat`, tenants' first-byte times) will say whether `rlat`/`wlat` targets or a
  measured `io.cost.model` would help.
- **SSD/NVMe hosts** get no iocost. Revisit if prod gains flash.
- **Toolchain re-hash** (Overboard `cmxnvkqmn`) runs in the server process and isn't moved by this.
