# CLAUDE.md

Guidance for working in this repo. `README.md` is the product story, `docs/guide/` the customer guides
(one per topic), `docs/README.md` the index of operator and design documents. A change to a command, a
`jkbase.toml` key, a limit or a price updates its guide in the same PR.

## What jkbase is

A self-hostable, multi-tenant platform that boots a **Firecracker microVM per project** (not a
container: a real VM with its own kernel). It hosts static sites, server apps (built server-side from
source), functions, raw UDP services and managed databases, serves an S3-compatible object store, public
files (optionally through a CDN), mail for apps and mailboxes, and terminates TLS.

**Threat model is load-bearing: ALL tenants are untrusted.** This is a Firebase-style public
offering, so isolation must hold against hostile actors; there is no trusted tier. The host must
never mount or parse a guest filesystem; builds are network-fenced; data disks are fenced
read-write-once; shared layers are dm-verity integrity-checked. When changing anything on the
host/guest boundary, assume the guest is adversarial.

This repo is **public**: no customer names, secrets or unfixed weaknesses in code, docs or PRs.

## Workspace layout (Rust, `crates/`)

| Crate | Role |
|---|---|
| `jkbase-server` | The main process: boot, project/database/mail VMs, deploys, metering. Parts split out of it (`-build`, `-egress`, `-offsite`, `-storage`, `-layer-plan`, `-mail-disk`, …) and who may depend on whom: `docs/server-crates.md`. |
| `jkbase-control` | The control API and store: projects, domains, secrets, quotas, deployments, mail, CDN zones, backup records. |
| `jkbase-orch` | Firecracker + jailer VM lifecycle (boot, drives, snapshot/restore, cgroups, seccomp). |
| `jkbase-substrate` | Pluggable storage roles: control store, lease, data disk, blob store. |
| `jkbase-proxy`, `-wsproxy`, `-routing` | HTTPS edge (TLS/ACME, wake, static files and public files without the VM); upgrade relay; the pure decision of who answers a request. |
| `jkbase-objectstore`, `-sigv4`, `-storage` | S3 engine; signatures; the authenticated service in front, and the slow tier. |
| `jkbase-cdn` | The CDN provider. |
| `jkbase-mail`, `-mail-admin` | The mail edge, a process of its own (send API, SMTP in and out); what the host asks of a mail VM. |
| `jkbase-backup`, `-seal`, `-s3`, `-keeper`, `-copycheck` | Off-host backups: format, encryption, remote client; the program that checks and deletes copies. |
| `jkbase-agent` | In-VM init (musl static): mounts layers, injects secrets, serves :80, supervises servers, functions, database, mail server. |
| `jkbase-common` | Shared types: `ProjectConfig` (the `jkbase.toml` schema), log framing, metered resources. |
| `jkbuild`, `jkbuild-types` | The in-VM build lifecycle and per-language buildpacks. |

`crates/jkbase-cli` is the `jkbase` binary; `sdk/` holds the JS and Rust object-store clients;
`sites/console` and `sites/www` are deployed as jkbase projects; `images/`, `tools/` bake and operate.

## Architecture quick map

- **Request:** HTTPS → `jkbase-proxy` (`Host` → project) → static file answered there, else wake if
  asleep (~125ms) → per-VM TAP → `jkbase-agent` :80 → app. Reserved hosts: `api.`, `storage.`, `auth.`,
  `<project>.db.`, `<project>.files.`.
- **Deploy:** tar → quota check → one throwaway build VM per target (fetch through the default-deny egress
  proxy, then the TAP is dropped and the compile runs offline) → content-addressed `erofs` layers →
  per-project metadata image (secrets, routes, layer list) → atomic `live` symlink swap → boot. The host
  reads blobs via `debugfs` + sha256, never mounts them. Versioned; ~10 kept; rollback flips the symlink.
- **Storage substrate:** single-host defaults are `redb`, flock, loop devices, local FS. Cluster backends
  (etcd / Ceph RBD / S3) are feature-gated and **not** the production path. The control plane must never
  depend on S3 for its own state.

## HA status

Single-host is the only production configuration today; the cluster backends are untested at scale.
HA is the next planned arc (tracked on Overboard, not in-repo).

## Build, test, run

```bash
cargo build --workspace                  # build everything
cargo build -p jkbase-server             # one crate
cargo test --workspace                   # unit/integration tests
cargo clippy --workspace --all-targets   # lint (CI runs this)
rustfmt --edition 2024 <files you wrote>   # never `cargo fmt --all`: the tree has deliberate drift

# The agent is a static musl binary the server hands to each VM:
cargo build -p jkbase-agent --release --target x86_64-unknown-linux-musl

# Object-store JS SDK tests:
cd sdk/js && node --test objectstore.test.mjs
```

### Branches, CI tiers, releases

PRs target `develop` (the default branch); branch from `origin/develop`. `main` is what prod deploys
and moves only by promotion (`gh workflow run promote.yml --ref develop -f sha=<sha>`, a `develop`
commit whose landing run passed); nobody can push to it. Per-PR checks test only the crates a PR changes (docs-only PRs build nothing); every
`develop` push runs the full suite. Tiers, protection, promotion and the CLI release steps are in
`docs/ci-tiers.md`: read it before changing CI or branch rules, promoting, or releasing.

Toolchain is pinned in `rust-toolchain.toml`. `.github/workflows/ci.yml` is the source of truth for
what must pass.

Mail server layer (`images/stalwart`, `tools/stalwart`, the agent's `mailbox/`): read `docs/mail-layer.md` first.

### Anything that needs a real microVM

**Never on the maintainer's workstation, however small or short:** no microVMs, QEMU, test containers,
`tools/dev test` or `#[ignore]`d on-box tests there. They run on the separate KVM test host (its name
and how to reach it are in memory, not here), never on prod. Compiling and ordinary unit tests are fine
anywhere.

Before a VM test, write down what decision its result could change; none, don't run it. One pass;
rerun only to confirm a fix or when the code can't explain a failure. No lab timings as forecasts for prod, no kill marathons.
Stop VMs and delete their disks when the run ends. Put these rules in every agent's brief.

`tools/dev` is the idempotent, pin-aware bootstrap for that host (`preflight deps assets rust kernel
rootfs toolchains baselayers net all doctor test`; `--check` for a dry run); `tools/dev test` builds a real
app in a microVM and curls it for HTTP 200. Prod target and deploy flow are recorded in memory too.

## Conventions

- **Match the surrounding code.** These crates have a distinct voice — terse, high-density doc
  comments that explain *why* and call out threat-model invariants (`P0-…` style). Mirror it; don't
  add generic boilerplate.
- **Commit as you go** in small atomic commits; branch first, don't push unless asked. Co-author
  trailer is required on commits (see harness instructions).
- **Plans/tasks live on the Overboard "jkbase" board**, not in-repo TODOs or harness tasks.
- **Hardening work is reviewed adversarially.** Security-relevant changes (isolation, egress,
  quotas, SigV4, fencing) get a multi-agent adversarial review before merge — assume any new
  host/guest seam will be probed for bypasses.
- Keep the storage substrate **pluggable**; don't bake in an S3 (or any single-backend) assumption
  for control-plane state.
