# Rust compile cache (warm `target/`)

> **Status (2026-12-31):** live since 2026-12-14.
> The status written below is from when this was written.

Status: design, 2026-12-14. Card on the Overboard jkbase board.

## 1. Problem

Every Rust build (`rust` server, `trunk` static) compiles the whole dependency graph from scratch.
The crate downloads already persist (the seal-captured warm cache, §9 P2-7 of
`build-subsystem-design.md`), but `target/` lives on the throwaway scratch drive. Over the month to
2026-12-12 the prod median was ~8.6 min per target for pimble and ~8.1 min for plotweb, billed as
wall-clock per build VM, and plotweb hit its build-minute cap.

**Goal:** a warm build of an unchanged or slightly changed app takes about 1–2 min per target. A
cold build is no slower than today. Nothing the threat model rules out becomes possible.

Out of scope: Rust *functions* (`jkbuild-function`, cargo-component), Go's GOCACHE, and any
cross-project sharing (sccache-style). Functions are a follow-up on the same mechanism.

## 2. Shape

A second persistent drive per build: the **compile cache**, `buildcache/{project}/cc-{target tag}.img`,
a sparse ext4 image the host creates empty and never mounts or parses (P0-3), one per
`(project, target)`. The guest puts `CARGO_TARGET_DIR` on it.

The difference from the existing warm cache (`vde`) is the trust boundary:

| | warm cache `vde` | compile cache `vdf` |
|---|---|---|
| written by | FETCH (no dependency code) | COMPILE (`build.rs`, proc-macros: tenant code, as root) |
| visible to the guest | from boot | **only after the seal** |
| persisted | as captured at the seal | as left at the end of COMPILE |
| later readers | the next build's FETCH (network up) | the next build's COMPILE (offline) only |

The rule that makes it safe: **what COMPILE writes is only ever seen by a later COMPILE of the same
`(project, target)`, which runs with the network already gone.** Nothing network-up ever reads it.

### 2.1 Attach after the seal (host)

Firecracker can't hot-add a drive, but it can repoint one (`PATCH /drives/{id}`, already used for
the data disk after a snapshot restore). So:

1. At boot the VM gets drive `ccache` (`vdf`) backed by a **placeholder**: a fresh 4 KiB all-zero
   file created in this jail, owned by the jail uid, never a link to anything shared. The real
   image stays at its persistent path, outside the jail.
2. At the seal, once `seal()` has returned `Ok` (the TAP is verifiably gone), the host renames the
   image into the jail (`ccache.img`) and `PATCH`es `ccache` to it. This runs while the VM is paused
   for the warm-cache capture; if the pause itself failed, it still runs, since the seal is what the
   rule needs, not the pause. Firecracker reopens the file, updates the virtio config space and
   raises a config interrupt, which the guest handles after resume (`virtblk_config_changed` →
   `set_capacity_and_notify`; a capacity change does not rescan partitions).
3. **Attempted means attached.** Firecracker's API has no transaction: a PATCH that errors or times
   out may still have repointed the drive. So from the moment the PATCH is sent, the image is treated
   as guest-written: it is kept only under the §2.2.5 rule, else deleted. Only an image that was never
   renamed into the jail (no seal, a seal failure, a rename failure) goes back untouched, with its old
   record.

So the guest kernel doesn't see a single byte of a COMPILE-written image before the network is
gone — not the partition-table probe at device registration, not an ext4 mount. A guest kernel bug
reachable through a crafted image (the tenant's root in COMPILE can write any bytes to `vdf`) gives
only kernel control of a later build VM of the same project, after its seal: that build already
runs the tenant's code as root, offline, so nothing is gained.

`ccache` is attached only when the warm cache (`vde`) is, so it is always `vdf` and never takes the
`vde` slot the guest mounts before the seal (and were it ever there, the guest would only see the
all-zero placeholder, fail the ext4 mount and fall back to its tmpfs). Firecracker's virtio-blk serial
is derived from the backing file, not the drive id, so it can't name the drive; the guest instead
requires `vdf` to be exactly the placeholder's 8 sectors before the seal.

Verified on this box (Firecracker v1.15.1, guest 6.12.92): PATCH while paused, then resume; the guest
logs `detected capacity change from 8 to 2097152` about 0.2 s after resume, does no partition rescan,
and mounts the image. The guest's wall clock at boot matches the host's (kvm-clock's wall-clock MSR;
no RTC needed).

Only toolchain images `rust` and `trunk` get one (keyed on the image, like
`SEAL_CAPTURED_TOOLCHAINS`, not on the tenant's `language` string), and only on a host with a build
network (no seal, no attach). The kernel cmdline carries `jkbase.ccache=1` so the guest knows to
wait for it; it is set only when the image was provisioned and its disk growth reserved (§2.4).

The console marker scan for the compile cache starts **after** the PATCH: a `[ccache] SYNCED` the
guest printed before it can't count. The marker is advisory, and that is in-model: a tenant who
forges it only gets an unclean image kept for its own later builds (§3).

### 2.2 Guest (jkbuild)

After `wait_for_seal` returns:

1. If `jkbase.ccache=1` and `vdf` was 8 sectors before the seal: wait up to 10 s for
   `/sys/block/vdf/size` to exceed the placeholder, then mount it at `/run/ccache` (`nosuid,nodev`; under the init's `/run` tmpfs, as the toolchain root is read-only). Any
   failure → build exactly as today (target on scratch); the host then deletes the image.
2. **Room guarantee:** if `/run/ccache` has less free space than the scratch drive's size (what a cold
   build has today), or fewer free inodes than a fresh ext4 of that size, delete `/run/ccache/target`
   first. A cold build therefore always has at least the room it has today; the image's logical size
   is twice the scratch size, so the cache can hold one full target plus churn.
3. **Toolchain stamp** (`/run/ccache/stamp`): `rustc -vV` of the toolchain this build compiles with, the
   target triple set, and a hash of every vendored source directory the workspace's
   `.cargo/config(.toml)` files point at (`source.*.directory`, `local-registry`; §4.1). A mismatch
   deletes `/run/ccache/target`.
4. **Source mtimes** (§4.2), and the manifest written **before** COMPILE starts.
5. **Target directory:** the cache's `/run/ccache/target` is bind-mounted onto the target directory
   cargo would use anyway (`cargo metadata --offline --no-deps`'s `target_directory`), so every path
   the tenant's build sees is the same as today. Trunk: its `wasm-bindgen` output dir under the target
   is deleted first (trunk reuses it without a fingerprint).
6. After COMPILE, success or failure (cargo leaves `target/` consistent after a failed build): unmount
   the bind, rewrite the manifest's high-water mark, `syncfs`, unmount, print `[ccache] SYNCED`. Any
   step failing prints nothing. The host keeps the image only if it saw that marker after the PATCH
   and the VM powered off by itself (`BuildOutcome::Completed`). A timeout, crash or OOM-kill deletes
   it (an unclean ext4 is never carried forward).

### 2.3 Host lifecycle (reuses `warm_cache`)

The compile cache is a second `CacheRequest` with a `LayerPolicy`, the same machinery as the
Dockerfile layer cache, so it inherits every at-rest rule:

- **Lineage** (`.meta`): project generation (P0-BC-1), and a **7-day max lineage age** — a cold build
  at least weekly.
- **Toolchain digest:** the image is bound to the sha256 of the toolchain image it was built under.
  A rebake of `rust.ext4`/`trunk.ext4` drops every compile cache built under the old one.
- **Extent hash:** sha256 over the allocated extents, recorded at promotion and checked at attach
  (host-side corruption at rest becomes a cold build, never a silently wrong `.rlib`). Reading up to
  the image's allocated size at each attach is host I/O bounded by the logical size; accepted.
- **Rotation** at 3/4 allocated, checked at attach and at promotion (Firecracker passes no discards,
  so host blocks only grow; an image past the mark is never kept).
- **Quota:** a returned image that would put the project over its storage quota isn't kept
  (`QuotaGate`); at rest it is billed by allocated blocks like every `buildcache/{id}/*.img`
  (`storage::project_reserved_bytes`).
- **Caches yield to real data.** Compile caches and Dockerfile layer caches are rebuildable, so they
  never cost a tenant a refused write: a deploy that fits the quota only without them sheds them at
  activation (as `df-` already does), an object-store PUT refused for the quota sheds them and
  re-checks once, and a data disk that would grow less than asked because of them sheds them first.
- **Promotion** under the per-cache lock and the deploy lock, crash-safe `.meta` order. Lock order:
  the warm-cache lock, then the compile-cache lock.
- **`--no-cache`** resets it. **Project delete** purges `buildcache/{id}/` (unchanged). After each
  build, `cc-*` images of targets that are gone or no longer build with `rust`/`trunk` are pruned with
  the orphan `df-*` ones.
- **Leftovers:** the leftover sweep and idle-age sweep cover `cc-*`; the boot reaper removes images
  a crash left inside a jail.
- **Returned files** are checked like the warm cache's: a regular file, fsynced, renamed to a unique
  sibling. Teardown is told the run's outcome, so it can drop a compile cache from a run that did not
  complete before anything else sees it.

Key: `cc-{target tag}`; the `cc-` prefix is reserved like `df-` (a language key starting with it gets
no warm cache), so the two never share a name or lock.

### 2.4 Disk admission

The guest can grow the image's allocation up to its logical size during the build. That growth
(`logical − allocated`) is reserved **without waiting** from the host build-disk budget, at provision
(sampled off the runtime, granted only if it fits now with nobody queued, so it never jumps the
fair queue) and held, RAII, until the VM has exited and promotion is done. If it doesn't fit, the
build runs without a compile cache (cold, logged). No change to `job_need` (no hold-and-wait, and
non-Rust jobs reserve nothing more); `RLIMIT_FSIZE` covers the image's logical size. The moves into
and out of the jail are renames (no copy).

Logical size: `2 × scratch_size_bytes` (8 GiB on prod), so the attach check (`len == size`) also drops
images made under an older size.

## 3. Threat model

All tenants are hostile. What each property rests on:

- **Per project, unseedable by others.** The image path is under `buildcache/{project}/`, created by
  the host, attached only to that project's builds of that target, purged with the project, and
  generation-checked so a recreated project of the same id never sees it. No cross-project key
  exists, so there is nothing to collide.
- **Host never mounts or parses it.** The host creates it with `mkfs` on a fresh file, renames,
  hashes raw extents, copies nothing, deletes. P0-3 holds.
- **Network-up code never reads it.** Attached only after the seal (§2.1); the seal itself is
  host-enforced and the guest's seal wait fails closed. FETCH of the next build runs before the
  image is attached, so a `build.rs` can't plant anything a fetch runs (the P2-7 rule the warm cache
  keeps by capturing at the seal is kept here by attaching at the seal).
- **Poisoning reaches only the tenant itself — in-model.** COMPILE runs the tenant's own code and its
  dependencies as root in the guest; it can write anything into the image (a backdoored `.rlib`, a
  forged fingerprint, a crafted ext4). The only reader is a later COMPILE of the *same* project, whose
  output the tenant controls anyway through its source. This is the same argument as fetch-phase code
  execution (`build-fetch-phase-code-execution`): the tenant can only hurt its own build.
  The one real difference is **persistence**: a malicious dependency could plant a backdoor that
  outlives its own removal from `Cargo.lock`. That is bounded by the 7-day lineage age, by any
  toolchain rebake, and by `jkbase deploy --no-cache` (the documented remedy after a compromised
  dependency, which also wipes the warm cache). The same bound already applies to the per-target
  artifact cache and to Go's compile-written GOCACHE.
- **Disk exhaustion.** Fixed logical size; growth reserved from the build-disk budget or the cache is
  skipped; at rest counted in the storage quota and refused at promotion past it; shed whenever it
  would cost the tenant a deploy, an object or data-disk room; rotated past 3/4 allocation; one image
  per `(project, target)`, pruned when the target goes.
- **Fail open.** Every failure — no image, bad `.meta`, stale toolchain, extent mismatch, no budget,
  PATCH failure, guest mount failure, no `SYNCED` marker, quota — is a cold build, never a failed
  deploy. The room guarantee (§2.2.2) keeps a cold build from failing on a full cache.

## 4. Correctness: a stale cache must never produce a wrong binary

### 4.1 What cargo already covers

Cargo's unit fingerprint and `-C metadata` hash include the `rustc -vV` output, the target, profile,
features, `RUSTFLAGS`, and the package id (path packages: their path; registry packages: name +
version + source; git: the commit). So a different compiler (an app-pinned `rust-toolchain.toml`
bump, PR #114), a different target, different flags or a dependency version change all produce
different artifact names and a rebuild. Registry and git sources are fingerprinted by identity, not
mtime, and live at the same `$CARGO_HOME` path every build.

Not covered by cargo: system libraries baked into the toolchain image that a `build.rs` links
against (`rust_native_libs`) without declaring them with `rerun-if-changed`. The **toolchain-image
digest** binding (§2.3) covers that: a rebake drops the cache.

Also not covered: **vendored sources** (`cargo vendor` with a `source.*.directory` or
`local-registry` replacement). Cargo fingerprints those packages by name and version only, so a
re-vendored crate whose version didn't change would be called fresh. The stamp (§2.2.3) hashes every
such directory a workspace `.cargo/config(.toml)` names (the app dir and its ancestors inside the
workspace), so any change there deletes `target/`.

### 4.2 Path sources: mtimes

Local (path) packages — the app's own crates — are fingerprinted by **mtime**: a unit is dirty when a
source file is newer than its dep-info. `prepare_workspace` copies `/src` with `std::fs::copy`, so
every file is "now" on every build: all workspace crates would rebuild (correct, slow). Preserving
upload mtimes instead would be *wrong*: redeploying an older tree, or a tree from a machine whose
clock is behind, could carry a changed file with an mtime older than the cached output, and cargo
would call it fresh.

So jkbuild assigns mtimes from **content**: a manifest on the cache (`/run/ccache/mtimes`) maps each
workspace path to `(sha256, assigned mtime)`. Before COMPILE, with `T` = the build's start time:

- a file whose hash matches its entry gets the recorded mtime;
- a new or changed file gets `T` and a new entry;
- a file's hash covers its mode bits too (an executable bit flipped is a change);
- a directory gets its recorded mtime if its sorted (kind, name) entries hash the same, else `T`
  (cargo's `rerun-if-changed=<dir>` scans directory mtimes, which is how a deletion shows);
- **symlinks** keep whatever mtime the copy gives them, but their targets are recorded; if any link
  was added, removed or retargeted since the last build, every workspace file gets `T` (a link can
  change what a path resolves to without any file's content changing, and cargo follows links).

The manifest is written (temp, fsync, rename) **before** COMPILE starts, with the high-water mark set
to `T`. If that fails, the build runs without the cache. A `target/` with no readable manifest beside
it is deleted (mtimes it was built against are unknown). After COMPILE the high-water mark is raised
to the time COMPILE ended.

A changed file's `T` is later than every output of an earlier build, so cargo rebuilds what it
feeds; an unchanged file's recorded mtime is no later than the build that first saw it, so its
outputs stay fresh.

**Clock.** That argument needs `T` later than every earlier build's outputs. `T` is
`max(now, high_water + 1 s)`, where `high_water` is the latest time recorded at the end of any
earlier build. A guest clock that steps backwards then causes extra rebuilds, never a missed one.
(The manifest is tenant-writable; a tampered one can only make the tenant's own build wrong — §3.)

### 4.3 What is left to the tenant

Build scripts that read files outside the package without `rerun-if-changed`, or environment
variables without `rerun-if-env-changed`, get cargo's normal incremental behaviour — the same as
on a developer's machine. `--no-cache` is the escape hatch.

One case differs from a developer's machine, so it is handled rather than left to the tenant: a
build script that writes generated sources **into the source tree** (e.g. prost/tonic with an
`out_dir` under `src/`). Each build starts from a fresh copy of the workspace, so the generated
file is gone while the cache still holds the build script's run as fresh, and rustc fails to find
it. A warm build must never fail where a cold one builds, so (`compile_cache/retry.rs`): a compile
that fails with a non-empty cached `target/` bound clears the cache and runs once more, cold, in
the same VM. A genuine compile error then costs one cold build, as every build did before the
cache. A cold retry that builds records `cold-only` on the cache, so later builds of that app
start cold at once instead of paying a doomed warm attempt first; a toolchain change (the stamp)
clears the mark, and the host's lineage rotation (7 days) starts a fresh image anyway.

## 5. Tests

- Unit (jkbuild): manifest mtime assignment (unchanged/changed/new/deleted, mode change, directory
  entry changes, symlink retarget, clock going backwards), manifest-first and missing-manifest wipe,
  room guarantee (bytes and inodes), stamp mismatch incl. vendored dirs, placeholder check, cmdline
  flag.
- Unit (orch): PATCH only after a successful seal; never before; image moved into the jail only at
  the seal; disposition table (marker-after-PATCH × outcome × attempted).
- Unit (server): key/prefix reservation, request only for `rust`/`trunk` with a build network,
  promotion/shed/prune/sweep of `cc-*`, no-budget → none, shed on object-store and data-disk
  refusal.
- On-box (`tools/dev test`, KVM): a real Rust server app built cold, then warm unchanged, then warm
  with one source line changed (and the new binary's behaviour checked, so a stale build fails the
  test), timed; plus corrupting the image at rest → cold build that still succeeds.

## 6. Deploy

Host binary (orchestrator + orch), and the `rust`/`trunk` toolchain images rebaked (new jkbuild).
Old toolchains ignore `jkbase.ccache=1` and never print `[ccache] SYNCED`, so a host ahead of its
toolchains just deletes the empty image after each build — safe in either order.
