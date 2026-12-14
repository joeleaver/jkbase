# Rust compile cache (warm `target/`)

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

1. At boot the VM gets drive `ccache` (`vdf`) backed by a 4 KiB all-zero **placeholder** inside the
   jail. The real image is moved into the jail too (`ccache.img`) but isn't attached.
2. At the seal, after `seal()` has returned `Ok` (the TAP is verifiably gone) and while the VM is
   still paused for the warm-cache capture, the host `PATCH`es `ccache` to `ccache.img`. Firecracker
   reopens the file, updates the virtio config space and raises a config interrupt, which the guest
   handles after resume (`virtblk_config_changed` → `set_capacity_and_notify`; a capacity change
   does not rescan partitions).
3. If the PATCH fails or times out, the image was never seen by the guest: it goes back untouched
   (re-promoted with its old record) and the build runs cold.

So the guest kernel doesn't see a single byte of a COMPILE-written image before the network is
gone — not the partition-table probe at device registration, not an ext4 mount. A guest kernel bug
reachable through a crafted image (the tenant's root in COMPILE can write any bytes to `vdf`) gives
only kernel control of a later build VM of the same project, after its seal: that build already
runs the tenant's code as root, offline, so nothing is gained.

`ccache` is attached only when the warm cache (`vde`) is, so it is always `vdf` and never takes the
`vde` slot the guest mounts before the seal. The guest also checks `/sys/block/vdf/serial` reads
`ccache` (Firecracker answers `VIRTIO_BLK_T_GET_ID` with the drive id) before using it.

Only toolchain images `rust` and `trunk` get one (keyed on the image, like
`SEAL_CAPTURED_TOOLCHAINS`, not on the tenant's `language` string), and only on a host with a build
network (no seal, no attach). The kernel cmdline carries `jkbase.ccache=1` so the guest knows to
wait for it.

### 2.2 Guest (jkbuild)

After `wait_for_seal` returns:

1. If `jkbase.ccache=1`: wait up to 10 s for `/sys/block/vdf/size` to exceed the placeholder, check
   the serial, mount it at `/ccache` (`nosuid,nodev`). Any failure → build exactly as today
   (target on scratch), print `[ccache] UNUSED`; the host then deletes the image.
2. **Room guarantee:** if `/ccache` has less free space than the scratch drive's size (what a cold
   build has today), delete `/ccache/target` first. A cold build therefore always has at least the
   room it has today; the image's logical size is twice the scratch size, so the cache can hold one
   full target plus churn.
3. **Toolchain stamp:** `rustc -vV` of the toolchain this build compiles with, plus the target
   triple set, recorded in `/ccache/stamp`. A mismatch deletes `/ccache/target` (space, not
   safety — see §4).
4. **Source mtimes** (§4.2), then `CARGO_TARGET_DIR=/ccache/target` for `cargo build` / `trunk build`.
5. After COMPILE, success or failure: write the mtime manifest, `syncfs`, unmount, print
   `[ccache] SYNCED`. The host keeps the image only if it saw that marker after the PATCH and the VM
   powered off by itself (`BuildOutcome::Completed`). A timeout, crash or OOM-kill deletes it (an
   unclean ext4 is never carried forward).

### 2.3 Host lifecycle (reuses `warm_cache`)

The compile cache is a `CacheRequest` with a `LayerPolicy`, the same machinery as the Dockerfile
layer cache, so it inherits every at-rest rule:

- **Lineage** (`.meta`): project generation (P0-BC-1), and a **7-day max lineage age** — a cold build
  at least weekly.
- **Toolchain digest:** the image is bound to the sha256 of the toolchain image it was built under.
  A rebake of `rust.ext4`/`trunk.ext4` drops every compile cache built under the old one.
- **Extent hash:** sha256 over the allocated extents, recorded at promotion and checked at attach
  (host-side corruption at rest becomes a cold build, never a silently wrong `.rlib`).
- **Rotation** at 3/4 allocated (Firecracker passes no discards, so host blocks only grow).
- **Quota:** a returned image that would put the project over its storage quota isn't kept
  (`QuotaGate`); at rest it is billed by allocated blocks like every `buildcache/{id}/*.img`
  (`storage::project_reserved_bytes`).
- **Promotion** under the per-cache lock and the deploy lock, crash-safe `.meta` order.
- **`--no-cache`** resets it. **Project delete** purges `buildcache/{id}/` (unchanged). Targets that
  are gone have their `cc-*` images shed with the `df-*` ones.
- **Leftover sweep** and idle-age sweep cover `cc-*` as they cover every image.

Key: `cc-{target tag}`; the `cc-` prefix is reserved like `df-` (a language key starting with it gets
no warm cache), so the two never share a name or lock.

### 2.4 Disk admission

The guest can grow the image's allocation up to its logical size during the build. That growth is
reserved **without waiting** from the host build-disk budget (`BuildDiskBudget::reserve_now`) for
`logical − allocated`, held until promotion is done. If it doesn't fit right now, the build runs
without a compile cache (cold, logged). No change to `job_need` (no hold-and-wait, and non-Rust jobs
reserve nothing more); `RLIMIT_FSIZE` covers the image's logical size. The move into and out of the
jail is a rename (no copy).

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
  skipped; at rest counted in the storage quota and refused at promotion past it; rotated past 3/4
  allocation; one image per `(project, target)`, shed when the target goes.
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

### 4.2 Path sources: mtimes

Local (path) packages — the app's own crates — are fingerprinted by **mtime**: a unit is dirty when a
source file is newer than its dep-info. `prepare_workspace` copies `/src` with `std::fs::copy`, so
every file is "now" on every build: all workspace crates would rebuild (correct, slow). Preserving
upload mtimes instead would be *wrong*: redeploying an older tree, or a tree from a machine whose
clock is behind, could carry a changed file with an mtime older than the cached output, and cargo
would call it fresh.

So jkbuild assigns mtimes from **content**: a manifest on the cache (`/ccache/mtimes`) maps each
workspace path to `(sha256, assigned mtime)`. Before COMPILE, with `T` = the build's start time:

- a file whose hash matches its entry gets the recorded mtime;
- a new or changed file gets `T` and a new entry;
- a directory gets its recorded mtime if its sorted entry names hash the same, else `T` (cargo's
  `rerun-if-changed=<dir>` scans directory mtimes, which is how a deletion shows).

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

## 5. Tests

- Unit (jkbuild): manifest mtime assignment (unchanged/changed/new/deleted, directory entry
  changes, clock going backwards), room guarantee, stamp mismatch, serial check, cmdline flag.
- Unit (orch): PATCH only after a successful seal; never before; disposition table (marker ×
  outcome × attached).
- Unit (server): key/prefix reservation, request only for `rust`/`trunk` with a build network,
  promotion/shed/sweep of `cc-*`, no-budget → none.
- On-box (`tools/dev test`, KVM): a real Rust server app built cold, then warm unchanged, then warm
  with one source line changed (and the new binary's behaviour checked, so a stale build fails the
  test), timed; plus corrupting the image at rest → cold build that still succeeds.

## 6. Deploy

Host binary (orchestrator + orch), and the `rust`/`trunk` toolchain images rebaked (new jkbuild).
Old toolchains ignore `jkbase.ccache=1` and never print `[ccache] SYNCED`, so a host ahead of its
toolchains just deletes the empty image after each build — safe in either order.
