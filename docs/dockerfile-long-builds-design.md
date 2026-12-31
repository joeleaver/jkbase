# Dockerfile long builds + layer cache — Design

> **Status (2026-12-31):** partly live since 2026-12-04: two-phase `fetch_stage`, the layer cache, `--no-cache`,
> per-project build timeout and vCPUs, and the build-disk budget. The checkpoint at the window (D6) is not built.
> The status written below is from when this was written.

> Status: **design, decided 2026-12-03 — D1–D9 accepted as recommended, D4 = no (§10).** Card `cmx846r7f001rkaf0nk567exg` (Overboard
> "jkbase"). Nothing here is built. Threat model: `docs/build-subsystem-design.md` §9 — every
> tenant is hostile, the host never parses a guest filesystem, network-up time is bounded.

## 0. Summary

A `builder = "dockerfile"` build runs **all of** `buildah build` while the network is up, so the
whole build must finish inside `fetch_deadline` (600 s) on 4 vCPU. A real Rust Dockerfile
doesn't. And every deploy rebuilds from zero, because container storage lives on the ephemeral
scratch drive.

**Recommendation, in one line:** don't lengthen the network window — move the long part out of
it. Concretely:

1. **Two-phase Dockerfile mode** (opt-in, `fetch_stage = "<stage>"`): the named stage builds
   online inside today's 600 s window; the host seals; the full build then runs **offline** for as
   long as the project's total timeout allows. Offline time only spends CPU/RAM, which are already
   budgeted and billed. This restores network-off compile for Dockerfile builds that opt in, a
   strict improvement on today (§9 of the build design lists Dockerfile `RUN` as fully online).
2. **Per-project, admin-set total timeout and vCPU count**, the same pattern as build memory
   (PR #117). The network window stays a single host-wide constant.
3. **A persistent per-(project, target) buildah layer cache**, captured **at the seal** like the
   Rust cache (P2-7, PR #97): raw sparse image, host never mounts it, billed against storage quota,
   aged out by lineage, tied to the project's generation, and admitted against a host-wide
   build-disk budget so no tenant can fill the host disk. Pulled base images and online-stage layers survive between deploys, so the online
   phase of a rebuild is usually seconds.
4. **Checkpoint at the window** (single-phase builds): just before the deadline the guest stops
   buildah cleanly so the finished steps are captured, and the build fails with "redeploy to
   continue". Lets a Dockerfile that only *barely* misses converge without restructuring.

Not recommended: a per-project network window (§3.1). It is the one knob the P0 bounds, and the
above makes it unnecessary for honest builds.

## 1. The problem, as built

| Fact | Where |
|---|---|
| `fetch()` runs the entire `buildah build` (FROM pull + every `RUN`) with the egress proxy env; `compile()` only `buildah from`/`mount`/`inspect`s the result, offline. | `crates/jkbuild/src/buildpacks/dockerfile.rs` |
| Build VM: 4 vCPU (`cpu.max 400000 100000`), 4096 MiB (per-project override, `QuotaLimits::build_mem_mib`), `BUILD_VM_TIMEOUT` 900 s (1800 s since 2026-12-24), `fetch_deadline` 600 s. | `crates/jkbase-server/src/main.rs` ~1985–2040 |
| The host seals on the guest's `[seal] FETCH-COMPLETE` **or** at `fetch_deadline`, whichever first. The deadline is the hard cap on a hostile build's network time. | `crates/jkbase-orch/src/build_vm.rs` ~578–600 |
| Dockerfile builds get no cache drive (`cache_target = (!is_dockerfile)…`); container storage is `<scratch>/containers/storage`. | `build_orchestrator.rs` ~1566; `dockerfile.rs::storage_dirs` |
| Dockerfile builds egress through the **public-any** proxy (`:3129`): no host allowlist, SSRF/public-IP pin kept, 80/443 only, never MITM (I-4); granted per lease, L2 source-guarded. | `egress.rs` `allow_any_public`; `BuildNet::acquire(true)` |
| An unchanged target is already **reused without a build VM** (per-target build key, PR #95), up to `MAX_ENTRY_AGE` 7 days. | `build_cache.rs` |

**Prod, 2026-12-03, project `joeleaver`:** VM booted 22:02:01 (900 s, 4 vCPU, 4 GiB) → 22:12:01
`fetch deadline reached; force-sealing network deadline_secs=600` → 22:14:24 `web: build script
exited with status Some(1)` (the in-flight `RUN` lost the network). The Dockerfile builds
ferropress-server, installs wasm-bindgen-cli twice and runs three wasm builds: ~10 min on 24
local cores, several times that on 4 vCPU. The tenant worked around it with prebuilt release
downloads; this design closes the platform gap.

## 2. What is bounded, and why

The invariants this design must keep (numbering local to this doc):

- **N1 — network time is bounded per build.** A build VM holds a network path for at most
  `fetch_deadline`. For Dockerfile builds that path is the public-any proxy: any public host on
  80/443. What the bound limits is *abuse of the platform's egress*: scraping or attacking third
  parties from jkbase IPs (OVH abuse reports, IP reputation), free bandwidth, and a worm in a
  compromised dependency propagating. Per-connection `CONN_TIMEOUT` (600 s) and 64 build-net
  slots bound the rest. Exfiltration of the tenant's own source isn't the concern (it's theirs).
- **N2 — network-off compile where claimed.** Code that runs after the seal can't reach the
  network. Today Dockerfile builds claim nothing here: every `RUN` is online.
- **N3 — offline writes never run online later (P2-7).** State written while offline by
  third-party code (a `build.rs`, a postinstall) must not persist into a later build's
  network-up phase, where it would get the network N2 denied it. The Rust cache meets this by
  persisting only the image **as captured at the seal**.
- **N4 — the host never parses a guest filesystem (P0-3).** Caches and artifacts cross the
  boundary as raw bytes; the host copies, hashes and moves images, never mounts them.
- **N5 — per-project isolation.** No build state crosses projects; a recreated slug inherits
  nothing. The `buildcache/{id}` purge + boot reap do this at rest; the deploy lock keeps a delete
  out while a build runs; the project generation catches what a failed purge leaves (§6.2).
- **N6 — shared host capacity is admitted, not assumed.** RAM through `BuildMemBudget` (fair per
  tenant); wall-clock billed as build minutes against a monthly quota.

Offline time is **not** in N1: a sealed VM has no network. Its cost is CPU, RAM and a build
slot for longer — N6 territory, already metered and admitted. That asymmetry drives the design.

## 3. Options weighed

### 3.1 Per-project network window (admin-set `fetch_deadline`)

Simplest: `jkbase quota --set-build-window <secs>`, the joeleaver build passes tomorrow.

- Widens N1 for exactly the projects where it's raised, and it is the only option that does.
  An admin knob that fixes builds will be raised whenever a build is slow; it drifts upward.
- A long online `RUN cargo build` runs every dependency's `build.rs` and proc-macros online. N2
  stays false for these builds forever.
- It doesn't scale: every Dockerfile that compiles needs a hand-set window, and the right
  number depends on vCPU, cache state and the host's load.

**Verdict: no** (D4, decided: no emergency lever either). Had one been wanted: ≤ 1800 s, admin-only,
logged per build, never a default.

### 3.2 Two-phase Dockerfile (split online and offline steps)

A Dockerfile is a DAG of stages. Multi-stage builds already separate "get deps" from "compile"
for layer caching; that's the idiom (`COPY Cargo.* ./ && cargo fetch`, then `COPY . . && cargo
build --offline`). The tenant names the online stage; we build it online, seal, and build the
rest offline. We never guess which `RUN` needs the network.

- N1 unchanged (phase 1 is inside the same 600 s); N2 **gained** for phase 2; total length is
  bounded by the total timeout, which only costs N6 resources.
- Costs the tenant a Dockerfile restructure, which is standard practice anyway.

**Verdict: yes — the core mechanism.** §4.

### 3.3 Persistent layer cache

Doesn't let a single build run longer, but makes most rebuilds fit: base-image pulls and the
dependency stage are reused, so phase 1 of a rebuild is seconds. Needed for the card's "a rebuild
reuses layers". Must meet N3–N5 and be quota'd. **Verdict: yes.** §6.

### 3.4 More vCPU per project

Shortens builds roughly linearly for compile-bound work, but 24 cores for 10 min is ~60
vCPU-minutes of work; to fit 600 s online you'd need ~24 vCPU per build. Not a fix by itself, a
good complement to 3.2: it shortens the offline phase. CPU over-subscription degrades (no OOM),
but a 16-vCPU tenant build halves everyone else's share. **Verdict: yes, admin-set, capped.** §5.

### 3.5 Checkpoint at the window (single-phase convergence)

The guest knows the deadline; shortly before it, stop buildah, flush, report synced. Completed
steps are captured; the build fails asking for a redeploy, which resumes from cache. Only helps
when **each** `RUN` fits the window (a 40-min `cargo build` never does). N1 unchanged per build;
the number of builds is bounded by build-minute quota. **Verdict: yes, after 3.2** (D6). §7.

## 4. Two-phase Dockerfile mode

### 4.1 Config

```toml
[servers.web]
builder     = "dockerfile"
dockerfile  = "Dockerfile"
fetch_stage = "deps"        # NEW: build this stage online, everything else offline
```

- `fetch_stage` is valid only with `builder = "dockerfile"` (parse-time error otherwise, like
  `language`). Grammar: a Dockerfile stage name (`[a-z][a-z0-9_.-]{0,63}`). It must name a
  `FROM … AS <name>` stage; the **guest** checks that (§4.4), the host only checks the grammar.
- It is part of the target's build-affecting config, so it enters the per-target build key
  (bump `BUILD_KEY_VERSION`).
- Passed to the guest as `jkbase.fetch_stage=<name>` (cmdline-safe by grammar; still run through
  `is_safe_cmdline_path`'s checks).
- Absent → **single-phase, exactly today's behaviour** (plus the cache, §6, and checkpoint, §7).

### 4.2 Guest flow

Phase 1 — **online** (inside `fetch`, before `seal_network`):

1. **Collect external images.** Scan the Dockerfile for every external reference: `FROM <ref>`
   whose `<ref>` isn't an earlier stage name, `COPY --from=<ref>`, `RUN --mount=…,from=<ref>`.
   Substitute global `ARG` defaults (the `ARG`s before the first `FROM`); jkbase passes no
   `--build-arg`, so defaults are the only values. An unresolvable reference fails the build:
   "`FROM ${BASE}`: no default for BASE; give the ARG a default". Parsing a tenant file **inside
   the tenant's own VM** is not P0-3: a parser bug hurts only that build.
2. `buildah pull` each external image (honours the cache, §6: already-present digests are skipped
   for pinned refs; tag refs re-resolve, as today).
3. `buildah build --layers --target <fetch_stage> -t jkbuild-fetch:latest …` with the proxy env.
   `--layers` is required: buildah's default for `build` is no intermediate-layer cache.
4. Record the fetch-stage image ID in `/scratch/fetch-image-id`.
5. `syncfs` the cache drive, print `CACHE-SYNCED`, print `FETCH-COMPLETE` (existing
   `signal_fetch_complete`), then `wait_for_seal` (existing, fail-closed, 300 s max).

Phase 2 — **offline** (start of `compile`, after the seal is confirmed):

6. **Reuse guard.** Re-run `buildah build --layers --pull=never --target <fetch_stage>` with the
   identical arguments and assert the resulting image ID equals step 4's. Equal means every step
   was a cache hit; anything else fails with "the fetch stage would rebuild offline (step N
   changed between phases)". This turns a silent offline `RUN` failure into a clear error and
   proves phase 2 starts from what phase 1 built.
7. `buildah build --layers --pull=never -f <dockerfile> -t jkbuild-app:latest <ctx>`, no proxy env.
   Any `RUN` that needs the network fails, as it should.
8. Today's `compile()`: `buildah from` / `mount` / `inspect` → one self-contained app layer.

Proxy env must not perturb the cache key between steps 3 and 6. Buildah passes
`HTTP(S)_PROXY` to `RUN` without recording it in history (`--http-proxy`, default true), so it
shouldn't; spike S1 proves it on-box before anything else is built. If it does perturb, phase 2
sets the same proxy env (pointing at a now-dead gateway) to keep keys identical.

### 4.3 What the host does differently

Nothing in `build_vm.rs`: the seal already fires on the guest's marker, and phase 2 already runs
until the total `timeout`. The orchestrator changes are the cmdline arg, the cache drive (§6),
the per-project timeout/vCPU (§5), and failure messages that name the phase.

### 4.4 Failure modes

| Case | Result |
|---|---|
| `fetch_stage` names no stage | Guest fails before any network use: "no stage named `deps`". |
| Phase 1 still running at 600 s | Force-seal (as today); the build fails: "fetch stage `deps` exceeded the 600 s network window". Checkpoint (§7) applies to phase 1 too. |
| Phase-1 image ID ≠ phase-2 reuse ID | Fails at step 6, names the first rebuilt step. |
| A later stage needs the network (`RUN curl`, `ADD https://…`, an unpulled image) | Offline failure naming the step; docs say "move it into the fetch stage". |
| Phase 2 exceeds the total timeout | VM killed, `TimedOut` (as today), message gives the project's timeout. |
| Guest never signals fetch-complete | Deadline seal; captured only if `CACHE-SYNCED` was printed earlier (`build_vm.rs` ~673), which is harmless: everything in the image was written online. Otherwise nothing persists. As today. |
| Remote `ADD <url>` / `ADD <git>` in the fetch stage | If buildah re-fetches remote sources to compute the cache key (S1), the reuse guard can never pass offline. The guest then rejects remote `ADD` in the fetch stage before building: "use `RUN curl …` in the fetch stage instead". |

### 4.5 joeleaver, restructured (illustrative)

```dockerfile
FROM rust:1.91 AS deps                          # online: phase 1
RUN cargo install wasm-bindgen-cli --version 0.2.x --locked   # cached after first build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates/*/Cargo.toml …                      # manifests only
RUN cargo fetch --locked

FROM deps AS build                              # offline: phase 2
COPY . .
RUN cargo build --release --offline --locked && …wasm builds…

FROM debian:bookworm-slim                       # pulled in phase 1 (step 1)
COPY --from=build /src/target/release/ferropress-server /usr/local/bin/
CMD ["ferropress-server"]
```

First deploy: phase 1 ≈ pulls + two `cargo install`s (online, inside 600 s on 4 vCPU — S5 to
confirm; if not, checkpoint §7 or a prebuilt wasm-bindgen covers it); phase 2 = the full
compile, offline, under a per-project timeout of e.g. 3600 s. Later deploys: phase 1 is all cache
hits (seconds); phase 2 recompiles (no compile cache in v1, D7).

### 4.6 As built (step 6)

Where §4.1–4.4 left a detail open, the safer option was taken:

- **Config and key.** `fetch_stage` is checked when the config is validated at deploy (refused
  unless `builder = "dockerfile"`; grammar `[a-z][a-z0-9_.-]{0,63}`), enters the per-target build
  key, and `BUILD_KEY_VERSION` is 3. The orchestrator refuses to boot a VM with a stage outside
  the grammar, and the guest fails the build on one, rather than fall back to single-phase.
- **Cmdline.** `jkbase.fetch_stage=<name>`, and `jkbase.fetch_deadline=<secs>` whenever the build
  is networked and sealed. The guest times the window from its own boot (`CLOCK_BOOTTIME`); the
  host started its clock before the VM booted, so the guest's end falls just after the host's
  seal and can never cut the window short. Both sides bound the window to `1..=86400` s
  (`MAX_FETCH_WINDOW_SECS`): the host refuses to boot outside it, rounding a fractional window up.
- **Scan (`jkbuild/src/buildpacks/dockerfile/{parse,words,heredoc,expand,scan}.rs`), two-phase
  only.** A single-phase build never reads its Dockerfile in the guest. The scan ports the parser
  buildah 1.44 itself uses (imagebuilder v1.2.21, with BuildKit v0.30.0's lexer for heredocs) and
  was checked against it: a leading BOM is skipped, only the `escape` directive is read (any other
  line, `# syntax=` too, ends the directives), continuations skip comment lines, heredocs open as
  `heredocsFromLine` opens them (`<< EOF` and `0<<EOF` do, a quoted `"<<EOF"` doesn't), and an
  unterminated heredoc is refused. `ADD` sources are cut at whitespace and each word then goes
  through `ProcessWord` (quotes and `\` removed whatever the escape directive), so `https\://…`
  and `htt"ps"://…` are the URLs buildah sees; `ARG`/`ENV` words are cut with `parseWords`.
  Variables (`$X`, `${X}`, `${X:-…}`, `${X:+…}`, `${X:?…}`) are expanded from `ARG` defaults, the
  Dockerfile's own `ENV`s (inherited through parent stages) and the
  automatic platform `ARG`s. A bare reference with no value is an error even before the first
  `FROM` (Docker reads it as empty; `FROM $BASE` with no default is reported, not built as
  `FROM ""`); other forms (`${X#…}`, `${X%…}`) are refused where the scan needs a value. Where
  buildah's reading turns on something the port can't reproduce exactly (a non-ASCII variable
  name or flag, a BOM mid-file, a `\u` JSON escape serde rejects, a `*.in` Dockerfile buildah
  runs through cpp), the Dockerfile is refused, not guessed at.
  `COPY --from=<n>` is a stage only if `n` is an earlier stage's index; any other name that isn't
  an earlier stage is an image, as in buildah. Images are collected from the stages the fetch
  stage and the final stage reach, not from unreachable stages.
- **Pulls.** A digest-pinned reference is pulled with `--policy missing`, a tag with `--policy
  always` (it re-resolves, as a plain build does); `FROM --platform=` is passed on. A failed pull
  fails phase 1, and a storage error retries the whole phase cold, as a single-phase build does.
- **The window, twice.** The guest stops phase 1 (pulls and build) at the window's end and fails
  with "fetch stage `deps` exceeded the 600 s network window (at `STEP …`)". The host's verdict
  stands on its own: a two-phase build its deadline sealed fails with the window message whatever
  the guest reports. Single-phase is unchanged: no guest deadline, and a deadline seal is not
  itself a failure.
- **Reuse guard.** As §4.2 step 6, with the ids in the scratch build dir (`fetch-image-id`,
  `guard-image-id`). The first rebuilt step is the first `STEP` header followed by an arrow that
  isn't `Using cache`; a guard that fails without one names the step it failed in. Phase 2 never
  wipes or retries the store: after the seal a cold rebuild could only fail.
- **Phase 2 failure** names the last step started and says the network is sealed after the fetch
  stage. A phase 2 that runs into the total timeout says so with the project's own timeout (the
  message used the default `timeout`, not the per-project one).
- **Remote `ADD` (§4.4, last row).** S1 showed buildah re-downloads a remote `ADD` to compute the
  step's cache key, so it can never replay offline. In two-phase mode it is refused in **every**
  stage, before anything is pulled or built: a source of the form `scheme://…` (any scheme) or
  `git@…`, after quote and escape removal. A source the scan can't expand (a variable only the
  base image's `ENV` could set, say) is refused too, since it may be remote. Heredoc sources and
  `COPY` are never remote. Single-phase builds are unchanged: the whole build runs online, so a
  remote `ADD` builds there as it always has. Inherited `ONBUILD` triggers come from the base
  image, which the scan doesn't read: an `ONBUILD ADD <url>` or `ONBUILD COPY --from=<image>`
  in a base fails offline in phase 2, naming the step.
- **Process trees (S3).** Every `buildah` command runs in its own process group. When it exits,
  or at a deadline (`SIGTERM`, then `SIGKILL` 15 s later), the group is killed; as the VM's init,
  jkbuild also kills every other process (`kill(-1)`) and reaps them, so a `RUN` step's orphan or
  a `setsid` daemon can't keep using the network or writing to the store. A process still alive
  10 s later forfeits the cache drive (no `CACHE-SYNCED`). This applies to single-phase builds too.
- **Not in this step:** checkpoint at the window (§7, step 8) and the on-box e2e (step 7).

## 5. Timeouts and vCPU (per project, admin-set)

Two new `QuotaLimits` fields beside `build_mem_mib`, same rules: `Option`, `#[serde(default)]`,
platform-admin-only to set (a tenant write carrying them is refused), bounded at the API.

| Field | Default | Bounds | Effect |
|---|---|---|---|
| `build_timeout_secs` | host default (1800; 900 until 2026-12-24) | 1800 ..= 3600 | `BuildVmConfig::timeout` for this project's build VMs. `fetch_deadline` is **not** touched. |
| `build_vcpus` | host default (4) | 1 ..= 16 | `vcpu_count` and `cgroup_cpu_max` (`<n>00000 100000`) together. |

CLI: `jkbase quota --set-build-timeout`, `--set-build-vcpus` (mirrors `--set-build-mem-mib`).

Knock-on changes:

- **Memory-budget wait bound.** `BuildMemBudget` waits at most `2 * BUILD_VM_TIMEOUT` (main.rs).
  With per-project timeouts the bound must be `2 * BUILD_TIMEOUT_MAX` (3600 s), or a long-held
  reservation turns into spurious "budget wait expired" failures.
- **No CPU budget.** Over-subscribed CPU slows builds but can't crash the host; RAM is the
  admitted resource and stays so. An admin who grants 16 vCPU accepts the share it takes. If
  that proves wrong in practice, `BuildMemBudget` generalises to (RAM, vCPU) tuples (D3).
- **Billing.** Build minutes bill wall clock (`BuildRun::wall`), not CPU — unchanged. A 16-vCPU
  build costs the same minutes as a 4-vCPU one of the same length; the grant is the admin's call.
- **Fairness of long builds.** A 60-min build holds its RAM reservation and one of the job's
  `max_concurrent` slots for 60 min. The per-tenant fair admission already keeps one tenant's
  backlog from starving others; no change.
- **Build-network slots.** The `NetLease` (one of 64 slots, plus a dockerfile lease's `:3129`
  grant) is released only when the VM exits (`build_orchestrator.rs` ~1741). A build sealed for
  50 min would hold a slot it can't use. Release the lease right after a successful seal; the TAP
  is already gone, and the grant revoke is idempotent.
- **CLI deadline.** `jkbase deploy` stops polling after a fixed 720 s
  (`jkbase-cli/src/commands/deploy.rs` ~131) and reports failure while the build runs on. The
  build-status response carries the build's deadline, and the CLI polls until it plus a margin.
  (Coordinate with the build-log card, which owns that response.) *As built:* the record
  carries `build_timeout_secs` (the VM timeout, not an absolute deadline, so client clock skew
  doesn't matter); the CLI polls until that timeout plus 300 s after the build last made
  progress, and keeps 720 s against a server without the field.

Tenant-settable timeouts (within build-minute quota) were considered and rejected: the cost a
long build imposes is on shared admission capacity, not only on the tenant's minutes.

## 6. The layer cache

### 6.1 Shape

One image per **(project, target)**, Dockerfile builds only:

```
{data_dir}/buildcache/{project_id}/df-{target}.sealcap.img     # sparse ext4, vde
```

- Created by the host with `build_empty_ext4` (as the language caches are): logical size
  `DOCKERFILE_CACHE_BYTES` = 16 GiB, sparse. That size must feed **both** `build_empty_ext4` and
  the VM's `fsize_limit_bytes` (today computed from `deps.cache_size_bytes`, 4 GiB,
  `build_orchestrator.rs` ~1694): a cache larger than the `RLIMIT_FSIZE` SIGXFSZ-kills Firecracker.
- The guest mounts it at `/cache` and points buildah's `--root` at `/cache/containers/storage`
  (runroot stays on scratch; it's runtime state) — **only if `/dev/vde` really mounted** (the same
  `/proc/self/mounts` check as `sync_cache_drive`). Otherwise storage goes on scratch, as today:
  the tmpfs fallback for `/cache` would put multi-GiB container storage in guest RAM.
  As built (`jkbuild::cache_drive`): the mount visible at `/cache` (the last entry for it) must be
  `/dev/vde`, ext4, read-write; a drive remounted read-only after an error counts as not mounted,
  for both the storage choice and the `CACHE-SYNCED` flush. `buildah build` gains `--layers`
  (buildah caches no steps without it). Fetch records the store it used on scratch, so compile
  opens the same one even when fetch fell back to scratch. Only the store persists: `RUN
  --mount=type=cache` targets live in buildah's cache dir under `TMPDIR`, which is on scratch, so
  they start empty in every build (the step images are what a later build reuses). Storage is
  native overlay only: the toolchain's `storage.conf` sets no `mount_program`, so buildah never
  falls back to the fuse-overlayfs the image carries.
- Beside it, a host-written, host-read `df-{target}.sealcap.meta` (JSON; the image path with
  `.meta` for `.img`, as every build cache has since step 3): project generation, lineage start
  (`cold_since`), toolchain digest, and the extent hash of the promoted image (§6.3). Its cache
  key (lock + sweep) is `df-{target}`. A language warm cache never takes a `df-` key (a tenant's
  `language` string that starts with it gets no warm cache), so the two kinds never share a name
  or a lock. After a build in which every target built or was reused, the layer caches of
  Dockerfile targets the project no longer declares are deleted (`prune_orphan_layer_caches`), so
  they stop being billed then rather than when they age out.
- Per target, not per project: two Dockerfile targets in one project neither serialize on the
  cache lock nor evict each other. The cost (a shared base image stored twice) is acceptable.
- **Persisted only as captured at the seal**: `persist_cache_from_seal = true`, the existing
  pause → seal → sparse copy → resume path. Everything written after the seal — phase 2's layers,
  `compile()`'s working container, a checkpoint's teardown — is discarded with the live image.

What that keeps, per mode:

| Mode | Captured at the seal |
|---|---|
| Two-phase | Pulled base images + fetch-stage layers. **Never** compile layers (N3). |
| Single-phase | The whole build's layers (it all ran online, so nothing offline is captured). |
| Checkpointed | The completed steps up to the checkpoint. |

The compile cache (phase-2 layers persisted so an unchanged `cargo build` prefix is reused
offline) needs a second store that is mounted only after the seal and that phase 1 can't make
the online side consume. It depends on buildah's additional-image-store layer lookup (S2). Out of
v1; D7.

### 6.2 Isolation (N4, N5)

- The host only creates, moves (into/out of the jail), sparse-copies, fsyncs, renames, hashes and
  deletes the file. It never mounts or reads it as a filesystem. Unchanged code paths from the
  Rust cache: promotion only of a regular file (no symlinks), stale captures swept.
- Per project: lives under `buildcache/{id}/`, so project delete purges it and the boot reap
  covers a crash-interrupted delete (main.rs ~2944, ~3061).
- **Slug reuse while a build is in flight.** Cache locks are keyed by slug, so tenant A's build
  of `foo` must never promote into `buildcache/foo/` after `foo` was deleted and re-registered by
  tenant B. Applied to **every** build cache, not only Dockerfile:
  1. **The deploy lock already serializes delete against builds.** `DELETE /projects/{id}` takes
     the per-project deploy lock (409 while a build runs), and the build job holds that lock from
     intake through activation — including the orchestrator's cache promotion (P0-BC-2). So a
     delete can't purge, and the slug can't be re-registered, under a live writer. (An earlier
     draft proposed cancelling builds on delete; with the lock it would close no hole, only turn
     the 409 into a cancel.) The promotion checks a witness of that lock and drops the capture if
     it was ever reached without it, so a refactor that detaches promotion fails cold, not open.
  2. **Project generation.** The control store gives each project a random 128-bit generation
     (store-owned: minted on first write, lazily for older rows; delete drops it with the row).
     The orchestrator reads it at attach, records it in `.meta` at promotion and checks it at
     every attach; the promotion itself (moved from `build_vm` teardown into the orchestrator)
     re-reads it and drops the capture if it changed or the project is gone. It promotes under
     the per-slug cache lock, so two promotions can't interleave the image and `.meta` renames;
     the old `.meta` is unlinked before the image rename and the new one written after, so a
     crash in between leaves no `.meta`. A missing or mismatched `.meta` → delete the image,
     build cold. This is what covers a delete whose best-effort `buildcache/{id}` purge failed:
     the leftover would otherwise be inherited by a recreated slug until the next boot reap.
- Never shared across tenants. Cross-tenant base-image dedup would need a host-side pull-through
  registry (verifying layer digests) — a separate design; the public-any proxy must stay
  non-MITM (I-4), so it can't be bolted onto the egress path.

### 6.3 Poisoning

| Threat | Mitigation |
|---|---|
| Tenant poisons its own cache. | Out of model: it only affects that tenant's own builds, which run its own code anyway. |
| Third-party code **offline** plants state that runs **online** next build (N3). | Two-phase: capture at the seal drops every offline write. Single-phase: nothing runs offline before the seal. `compile()` (offline in both) is discarded too. |
| Third-party code **online** tampers with an earlier cached layer in place (overlay dirs are root-writable; `chroot` isolation isn't a boundary), so a one-off compromise outlives the bad dependency version. | Same posture as today's live-persisted node/bun caches, bounded: **max age** — `.meta` carries `cold_since`, set only when an image is created empty and copied forward unchanged on every promotion (a file's mtime resets on each promote, so it can't be used); the host deletes the image once `cold_since` is over 7 days old (matches `MAX_ENTRY_AGE`), so a project that deploys daily still gets a cold rebuild at least weekly; a **tenant reset** (`jkbase deploy --no-cache`, D8) deletes the image before the build (as built: every build cache the build's targets attach, language caches too, and it implies `--rebuild`); **toolchain change** (the `dockerfile.ext4` digest differs from the one recorded with the image) drops it, since buildah's storage format is tied to its version. Guest-side re-verification of layer digests is possible but costly and only defends a tenant against code it chose to run; not in v1. |
| Host-side corruption or tampering at rest (bit rot, a botched restore). | At promotion the host records an **extent hash** of the capture in `.meta`: sha256 over the allocated extents (`SEEK_DATA`/`SEEK_HOLE`) and their offsets, so holes cost nothing. Before attach it re-hashes and drops the image on mismatch. Raw bytes only (N4). Seconds per GiB of allocated data; a modest defence, kept because it is cheap. |
| A corrupt image (torn write, ENOSPC mid-capture). | The guest's mount fails → tmpfs fallback → no `CACHE-SYNCED` → nothing captured → the live image goes with the jail (`CacheDisposition::Drop`). Self-heals to cold. buildah storage that mounts but is inconsistent: the guest probes the store before the build (`buildah images`, then `buildah rm --all`) and wipes `/cache/containers` if either fails; a build that fails with a storage error (a buildah `Error:` line naming an unknown layer or image, or one of the store's own records — its `overlay/l/` link dir, its `overlay-layers`/`-images`/`-containers` records, or a container's overlay mount failing on a missing lower layer — but not a failed `RUN`, and not a path under a container's merged rootfs, so `COPY --from=x /missing` or a bind mount with a missing source keeps the cache; the Dockerfile instruction an error quotes is ignored) wipes it and runs once more cold, which is then captured. A wipe that fails (a `RUN` step can leave files root can't unlink) puts the store on scratch for that build and forfeits the drive: no `CACHE-SYNCED`, so nothing of it is kept. |

### 6.4 Size, quota, eviction

- **Billing:** already handled. `jkbase_common::storage::footprint` bills every image under
  `buildcache/{id}/` by allocated blocks. Phase-2 writes allocate blocks only in the live image,
  which is discarded; the captured copy carries phase-1 blocks only.
- **Quota at persist time:** if promoting the capture would push the project over
  `storage_bytes_max`, the orchestrator doesn't promote; the build record says "layer cache not
  kept: storage quota". The build itself still succeeds. This bounds what a project *keeps*, not
  what a running build can write — see host disk admission below. As built: layer caches only
  (language caches keep today's behaviour); the footprint compared with the cap is the larger of
  the live deployment's and the build's staged deployment's reserved bytes, with the capture
  already in `buildcache/{id}/` (so counted by its allocated blocks). A staged deployment other
  targets are still writing counts as far as it is written.
- **Quota at activation (the exact check).** The promotion gate runs before the deployment is
  fully staged (and before activation extracts server rootfs tarballs), so it can keep a capture
  that activation's storage cap then counts on top of the whole deployment: cap 10 GiB, capture
  6 GiB, artifact 5 GiB passes the gate and is refused at activation, on every rebuild. So a kept
  layer cache must never cost a deploy: when activation's cap would refuse a deploy that fits
  without the project's layer caches, it drops them all (each under its per-cache lock, after the
  pre-activation refusal checks pass, so a deploy refused for another reason keeps them), checks
  again, and deploys; the build record's `notes` says "layer cache not kept: storage quota". This
  covers every activation (a build, an artifact deploy, a schema push), and reused targets' caches
  too, which the promotion gate never saw. Moving the gate after staging instead was rejected: it
  would still run before rootfs extraction, so it could still undercount.
- **Host disk admission (the disk-fill bound).** A build VM's RW drives are guest-fillable to
  their logical size, and the seal capture writes up to another cache's worth: for a Dockerfile
  build ~16 + 6 + 16 GiB live plus 16 GiB of capture. Build-cache images are a known gap in the
  storage quota (`storage.rs` module docs: counted by allocated blocks in both views), and quota is
  checked only at intake, so one tenant with several projects could fill the host disk and
  ENOSPC every tenant's data disks. Two host checks close it:
  1. **Admission:** a host-wide build-disk budget, the disk twin of `BuildMemBudget` (same fair
     per-tenant admission), taken **once per build job, at intake, before the job's first
     write**, for the job's whole worst case (`build_orchestrator::job_need`). The upload is
     surveyed in memory first (`workspace::unpack::survey`): what its unpack will charge,
     exactly (refused past the project's storage quota, as a deployment past it is refused at
     activation anyway, so a gzip bomb is refused with nothing written), a bound on one link
     pass over it, and a bound on any subtree's content; its `jkbase.toml` is read from the
     archive, so the targets are known too. The job then asks for
     `files + per_vm`, plus up to `n − 1` more `per_vm` steps, `n = min(targets,
     max_concurrent)`:
     - `files = U + P·(K + 2 blocks) + sidecars + the job's own directories + Σ out_t`: the
       unpack `U`, one link pass `K` per target build input and committed site (`P` of them),
       the rendered sidecars, and one output drive's logical size per target for what it
       collects (or replays from the build cache: the two share that cap).
     - `per_vm`, the most over the job's targets of scratch + output + source image + cache +
       one cache-capture allowance + the console log (`console_log_max_bytes`, guest-filled).
       The cache is the one the target attaches: a Dockerfile build's 16 GiB layer cache
       (always captured at the seal, so counted twice), so 16 + 6 GiB of drives plus 2 × 16 GiB
       plus its source; any other build's configured warm-cache size. The source image is
       bounded from the survey's content bound; a cache image longer than its request's size
       is dropped at attach, so the cache's real size is within it.
     **Scale-down:** when its turn comes, the job is granted the most VM steps that fit now (at
     least one, else it waits) and runs at most that many VMs at once. Its VMs draw on slots of
     that grant (`host_writes::VmPool`), never on the host-wide budget: a VM whose actual need
     is past its slot fails, it never waits for more. **No hold-and-wait:** a job waits only
     before it holds anything; once admitted, it never asks the disk budget again; the memory
     budget is asked only by a VM already holding its disk slot, and a memory holder is a
     running VM that waits on nothing. So no cycle of waits can form. A request whose minimum
     (its files and one VM) can never fit, even once every running build releases, is refused
     at once with a message that names its own size and no host detail; a momentary dip in
     free space is not a refusal (a re-sample must agree). Otherwise it waits, bounded, in its
     tenant's fair queue, so one tenant's queued deploys can't starve another's.
     Every write into the job's two trees, its workspace (the unpacked upload, each target's
     build input, images and temporaries) and its staged deployment, is charged before it is
     made, by the only code that writes there (`build_orchestrator::workspace`), and refused
     past what the admission reserved. **Progressive release:** the admission is worst-case,
     and each part goes back as soon as it is known unused, never while its bytes may still
     exist or be written. After intake, the job keeps what it wrote plus what its targets may
     still write (`targets·pass + Σ out_t`) and releases the rest. When a target's collection
     (or reuse) ends, its `out_t` is trimmed to what it staged, in whole blocks; its build
     input's link pass is released whole once its scratch delete is seen to remove it. A VM
     slot whose target's files are deleted is kept only while the job has a target still to
     start that its free slots can't cover, else released at once (if the delete fails, it is
     retired and passes to the job); the pool never asks the budget again, so released slots
     are never re-taken. The job's remaining files go once its trees are gone (the workspace
     always, the staged deployment on failure; on success it is handed to activation, where
     the storage quota governs what is kept). If a delete fails, the reservation is never
     released. A release only gives bytes back and never waits, so the no-hold-and-wait
     argument is unchanged; and it never goes below what is charged (held ≥ charged ≥ the
     bytes that exist), while every write is charged first and refused past held. Nothing is copied: the build input,
     committed site content and staged DB files are hard-linked from the unpacked upload (one
     directory entry each), and a reused build-cache file is hard-linked and charged its full
     size (the cache may prune it while the link lives). A file that can't be linked fails the
     write; no copy fallback.
     The budget is the data-dir filesystem's free space minus a reserve, sampled at each
     admission **minus the outstanding reservations** (this double-counts blocks running
     builds already wrote, which errs safe; not subtracting would let builds admitted together
     overcommit). The reserve is not a fixed number: it is the unallocated remainder of every
     tenant data disk (logical minus allocated, the same quantity `storage.rs`'s Reserved view
     protects) plus a fixed floor (`--build-disk-floor-gib`, default 16, at least 4), so builds
     never eat space the data disks may still claim. Free space is re-sampled while builds
     wait; a head that can never fit, across a re-sample, is refused and the next considered.
     The memory budget is fixed, so its head is never refused this way.
     Archives are unpacked only if every entry is plain: a relative path (no `/` root, no `..`)
     at most 128 deep, a file, directory or link, and at most a million entries; tar-rs would
     otherwise create parents nobody charged (it strips a leading `/`) or write a device entry
     as a file of any size. **Inodes** are bounded per job by that entry cap, and per host only
     through bytes: every entry is charged at least a block, so the admitted jobs create at
     most their reservations / 4 KiB inodes, about four times ext4's default share (one per
     16 KiB); the floor's share of inodes covers that excess.
  2. **Capture:** before the seal-time copy, skip the capture (nothing persists) if the live
     image's allocated size exceeds the VM's capture allowance or free space minus the reserve.
  Counting Dockerfile caches at logical size in the quota's Reserved view was considered: it
  would charge every Dockerfile project 16 GiB per target up front, more than most quotas.
  Admission bounds the host; the quota bounds what is kept. D9.
- **Guest GC (before phase 1):** keep images and layers referenced by the last two builds' tags,
  `buildah rmi --prune` the rest. Above 75 % of the filesystem, wipe and start cold.
  **As built, with keep tags.** On the dev box (buildah 1.44), a plain `rmi --prune` deletes every
  untagged image, which with `--layers` is every intermediate step and, in a multi-stage build,
  the whole non-final stage chain: the deps stage the cache exists for. `--save-stages` doesn't
  tag stages either. So after every build, success or failure, jkbuild tags each step image
  buildah reported (`--> <id>`, `--> Using cache <id>`) `localhost/jkbuild-keep:<seq>-<i>`; GC
  untags every seq but the newest two, then prunes. In the spike (three builds of a two-stage
  Dockerfile, GC, rebuilds) the last two builds stayed fully cached and the oldest one's deps
  stage was removed. Pulled base images keep their own tags and are bounded by the 75 % wipe. A
  `RUN` step can print a forged `-->` line; it only pins (or fails to pin) images in its own
  store, so tagging is best-effort and capped at 1024 tags per build.
- **Host eviction:** (a) lineage max age 7 days (above), checked at attach and by the build-cache
  sweep (boot, then every 6 h; step 3), so an idle project's cache is deleted too; (b) allocated size above
  75 % of logical → delete at the next build. (b) exists because Firecracker's virtio-block doesn't pass guest discards through to
  the backing file (S4: confirmed statically for v1.15.1), so blocks the guest frees stay allocated on the host
  and billed; rotating is the honest way to give them back.
- **Capture cost:** the VM is paused while the allocated blocks are copied, under
  `CACHE_CAPTURE_TIMEOUT` (240 s; it must stay below the guest's 300 s wait for the seal). A Rust
  base + deps stage is ~3–6 GiB → seconds to tens of seconds on an idle disk, minutes under the
  build I/O cap of a host on spinning disks (`build-io-priority-design.md`). If it times out,
  nothing persists (existing rule). Reflink copies (`FICLONE`) make this O(1) where the data dir is XFS/btrfs; an implementation detail, not a decision.

### 6.5 Storage substrate

The cache is **node-local, disposable scratch**, not one of the substrate's four roles: losing it
costs a cold build, never correctness. That is the property to preserve; it's also why this
design adds no dependency on any blob backend. When the HA layer lands, two options, neither
assuming S3: route a project's builds to the node holding its cache (affinity hint, fall back to
cold), or publish captured images through the **blob-store role** (content-addressed by the sha256
already recorded in `.meta`) with the current pointer in the **control store** under a
**lease**-fenced write. Decided then, not now.

## 7. Checkpoint at the window

For any build (single-phase, or phase 1 of two-phase):

1. The host passes the remaining window as `jkbase.fetch_deadline=<secs>` (the guest's clock
   starts at boot, close to the host's `client.start()`).
2. At `deadline − 60 s`, jkbuild sends `SIGTERM` to buildah, `SIGKILL` 15 s later, then
   `buildah rm --all` (drops the half-built working container; committed layers stay).
3. `syncfs`, `CACHE-SYNCED`, `FETCH-COMPLETE` → the host captures before its own deadline fires.
4. The build fails: "the 600 s network window ran out during step N of M; steps 1..N−1 are
   cached — redeploy to continue, or split with `fetch_stage`". It names the step so the tenant
   can see when a single step can never fit.

Host behaviour is unchanged: a guest that misses the margin is force-sealed and captures nothing,
as today. A hostile guest gains nothing: it already controls when it reports synced; its network
time per build is still ≤ 600 s; its number of builds is bounded by build-minute quota.

Guard against a non-converging loop: if a redeploy checkpoints at the same step with no new
layers, the message says so ("step N alone exceeds the window").

## 8. Interactions

- **Per-target build reuse (PR #95):** a deploy with no input changes already skips the VM. The
  layer cache matters for *partial* changes and for the weekly `MAX_ENTRY_AGE` rebuild.
- **Build log card `cmx846v51001skaf0opy1whwj`** (not this design): the new failures (window ran
  out at step N, reuse guard, offline network use) must reach the tenant through whatever that
  card ships; they're written to the build record's log tail now.
- **Toolchain:** `dockerfile.ext4` changes (jkbuild only; buildah is already baked). Needs a
  rebake + ship per the toolchain-rebake recipe; the version digest also keys cache invalidation.
- **`build_orchestrator.rs` is 10.4k lines.** The implementation must not grow it: the Dockerfile
  build path (sizing, cache drive selection, cmdline) moves into its own module first
  (`build_dockerfile.rs`), per the repo's file-size rule.
- **Docs:** `docs/build-subsystem-design.md` §9's "builder = dockerfile runs every RUN step
  online" gains "unless `fetch_stage` is set"; user docs get the two-phase pattern.

## 9. Spikes (on the KVM test host, before implementation)

| # | Question | Pass condition | If it fails |
|---|---|---|---|
| S1 | Does a `--layers` cache hit survive dropping the proxy env between invocations? Does a fetch stage with remote `ADD` hit offline? | Step 6 ID equals step 4 ID with and without proxy env, and with an `ADD <url>` step. | Keep identical (dead) proxy env in phase 2; reject remote `ADD` in the fetch stage (§4.4). |
| S2 | Does `buildah build --layers` look up cached layers in an `additionalimagestores` RO store? | Phase 2 hits layers from a second store. | D7's compile cache needs another design; v1 unaffected. |
| S3 | Is storage usable after `SIGTERM`/`SIGKILL` of buildah mid-`RUN`? | Next `buildah build --layers` reuses steps 1..N−1. | Checkpoint keeps only fully-completed builds' layers; §7 shrinks to "cache what completed". |
| S4 | Does FC v1.15.1 virtio-block pass `discard`? Capture time for a 6 GiB store on prod disk? | Measured. | Eviction (c) stays; adjust timeout if needed. **Result (discard, static):** the v1.15.1 binary has no block discard / write-zeroes / `PUNCH_HOLE` / `fallocate` support (its only discard strings are memory, virtio-mem); so freed guest blocks stay allocated and the 75 % rotation stays. Capture time on prod not yet measured. |
| S5 | Does the joeleaver `deps` stage (pulls + 2× `cargo install wasm-bindgen-cli`) fit 600 s on 4 vCPU? | < 500 s cold. | Checkpoint covers it in two deploys, or prebuilt wasm-bindgen. |

## 10. Decisions

**Decided 2026-12-03 by Joe: all nine as recommended.** D4 is no, with no emergency lever.

| # | Decision | Recommendation (accepted) |
|---|---|---|
| **D1** | Long Dockerfile builds go through an opt-in **two-phase mode** (`fetch_stage`), not a longer network window. | **Yes.** Keeps N1 at 600 s and gains N2 for builds that opt in. |
| **D2** | Per-project **total build timeout**, admin-only, from the host default (900 s then, 1800 s since 2026-12-24) to 3600 s; memory-budget wait bound moves to `2 × 3600 s`. | **Yes.** Offline time costs only admitted, billed resources. |
| **D3** | Per-project **build vCPUs**, admin-only, 1..=16, with **no** CPU admission budget (RAM stays the admitted resource). | **Yes, no CPU budget for now.** Revisit if a big grant visibly slows others. |
| **D4** | A per-project **network window** override. | **No.** No emergency lever either. |
| **D5** | Persistent **layer cache** per (project, target), captured at the seal, 16 GiB sparse, billed by blocks, 7-day lineage max age, rotate at 75 %. | **Yes.** |
| **D6** | **Checkpoint at the window** (§7). | **Yes, shipped after D1/D5**, pending S3. |
| **D7** | **Compile-layer cache** for two-phase builds (a second store, mounted only after the seal). | **Not in v1.** Revisit after S2; it trades N3 complexity for faster offline phases. |
| **D8** | Tenant-facing cache reset: `jkbase deploy --no-cache` (drops the image before the build). | **Yes.** Cheap, and the tenant's answer to "my cache is weird". As built it resets every build cache the targets attach (language caches too) and implies `--rebuild`: a reused artifact would otherwise skip the VM and the reset with it. |
| **D9** | Bound host disk with a **build-disk admission budget** (logical drive sizes reserved per build VM, fair per tenant) plus a free-space check before capture, rather than counting caches at logical size in the storage quota. | **Yes.** It also closes today's gap for language-build caches. |

## 11. Implementation plan (after decisions)

1. **Spikes S1, S3, S5** on the KVM test host (`tools/dev test` harness, a real buildah in a build VM).
2. **Refactor:** split the Dockerfile path out of `build_orchestrator.rs` (no behaviour change).
3. **Isolation and disk fixes that apply to all build caches:** project generation + `.meta`
   (lineage age, boot/periodic sweep), promotion moved into the orchestrator under a deploy-lock
   witness, build-disk admission budget, capture free-space check. They apply to today's Rust and
   language caches too, so they can ship first, on their own.
4. **Quota fields** (`build_timeout_secs`, `build_vcpus`): control store, admin API + CLI,
   orchestrator wiring, budget wait bound. Unit tests for bounds and tenant refusal.
5. **Layer cache:** host image lifecycle (create/attach/meta hash/evict/quota-gated promotion),
   `persist_cache_from_seal` for Dockerfile; guest `--root` on `/cache`, GC, cold-wipe on storage
   error. Tests: `cache_disposition` table already covers persistence; new tests for meta-hash
   mismatch → drop, age/idle/size eviction, quota refusal.
6. **Two-phase mode:** config + validation + build key, cmdline, guest FROM scan (unit-tested on
   ARG/stage/`--from` cases), phase split, reuse guard, phase-named errors. *Built:* §4.6, with
   remote `ADD` refused in two-phase mode and buildah's process tree killed after every command.
7. **On-box e2e:** a two-phase Rust Dockerfile whose phase 2 exceeds 600 s builds and serves 200;
   a source-only change rebuilds with phase 1 all cache hits; an offline `RUN curl` in phase 2
   fails with the named step; a deadline-crossing phase 1 fails with the window message.
8. **Checkpoint** (D6) after S3, with its own e2e (two deploys converge).
9. Rebake `dockerfile.ext4`, deploy host, set joeleaver's timeout/vCPU, prove the card's done-when
   on prod: a ~10-min Rust Dockerfile build succeeds; a rebuild reuses layers.

Security review: adversarial, multi-agent, before merge (CLAUDE.md: anything on the host/guest
seam). Focus: the capture boundary in two-phase mode, the cache attach/promote path (generation,
lineage), build-disk admission, admin-only enforcement of the new quota fields.
