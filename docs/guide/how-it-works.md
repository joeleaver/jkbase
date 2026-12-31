# How it works

A single `jkbase-server` process is the control plane, the reverse proxy, and the orchestrator:

- **Routing & TLS.** The proxy terminates HTTPS (DNS-01 ACME for the wildcard, HTTP-01 for custom
  domains, DNS-01 via CNAME delegation for tenant wildcard domains), maps the request's `Host` to a project, and forwards over a per-VM TAP/bridge. Reserved
  hosts short-circuit that: `api.` (the control API), `storage.` (object store), `auth.` (the
  per-project JWT issuer), and `<project>.db.` (the managed-database TLS reach edge). The console is
  just a normal jkbase project on `console.<domain>`. Raw UDP is routed by port, not `Host`.
- **On-demand boot & hibernation.** Idle projects (default 5 min) hibernate to a snapshot; the next
  request — HTTP *or* the first UDP datagram — wakes them in ~125ms. A project
  over its monthly bandwidth cap is put to sleep whole, a dedicated database's VM included, and
  stays parked until the monthly reset or a raised cap; until then deploys, git pushes (to
  any branch), rollbacks, restarts, and database schema changes, restores, backups and queries are
  refused. The cap counts the traffic of all its VMs
  plus the mail it sent, the bandwidth `jkbase usage` shows; downloads from `storage.` are shown beside
  it and don't count yet.
- **Requests when a VM stops** (deploy, restart, rollback, sleep, delete). A `GET` or `HEAD` that has no
  answer yet goes to the next VM, once; any other request the VM was handed gets a `502`, as the app may
  have acted on it already. Requests that arrive while a deploy, restart or rollback swaps the VM wait up to
  30 seconds for the new one. A `GET` that takes the app longer than the idle timeout runs again after the
  sleep, and gets a `502` if the app falls asleep over it a second time. A response that
  has begun is cut off so that the client sees it is incomplete, and WebSockets close. Going to sleep leaves
  those two open: they go on when the snapshot wakes.
- **Static files without the VM.** Where the operator has switched it on (`/static-edge`, per project or for
  everyone), the proxy answers static requests itself from the live deployment, so a sleeping site needs no
  wake. A page of a project that also has an app wakes it in the background. These bytes count towards the
  bandwidth cap. Anything else, or over the proxy's limits, goes to the VM.
- **Compressed static files.** The files the proxy serves itself go out as Brotli or gzip to browsers that
  accept it: text, scripts, `.wasm`, `.json`, `.svg` and the like, up to 128 MiB each. There is nothing to
  configure: the copies are made in the background after a deploy, and until then the file is sent as it is.
  Bandwidth counts the bytes sent. The live version's copies count as storage, but never stop a deploy or an
  upload: they go when the project needs the room.
- **Per-project microVM.** Each project boots its own kernel under Firecracker + the jailer with a
  content-addressed, layered read-only rootfs (shared Wolfi base + per-language runtime, page-cached
  across tenants) plus a thin app layer. An in-VM `jkbase-agent` mounts the layers, injects secrets,
  supervises servers/functions/the database, and serves the app on port 80.
- **Storage substrate.** Storage is abstracted behind four pluggable roles — control store, lease,
  data disk, and blob store. The single-host defaults are `redb`, file locks, loop devices, and the
  local filesystem; cluster backends (etcd, Ceph RBD, S3-compatible) exist behind feature flags but
  are **not** the production path yet. The platform never assumes S3 for its *own* state — object
  storage is a product it serves, not a dependency it leans on.

## Why microVMs instead of containers?

Because "all tenants are untrusted" is a load-bearing assumption here, not a slogan. A shared kernel
is a shared fate; a hypervisor boundary is not. Every project boots its own kernel under Firecracker
+ the jailer, builds run in sealed VMs with **default-deny egress** (a build can reach pinned package
registries and nothing else — no SSRF into your control plane) and a **fetch-then-seal** model (the
host tears the network down before the offline compile), shared base layers are integrity-checked
with **dm-verity** (a poisoned shared layer can't ride into every tenant), and data disks are fenced
read-write-once so a restored or relocated VM can never scribble on a disk another VM still holds.
It's more moving parts than `docker run`. It's also a lot harder for tenant #2 to ruin tenant #1's
afternoon.

## Status

Single-host is the production configuration today. Static sites, server apps (Bun/Node/Rust/Python/Go
+ Dockerfile), functions (Rust/JS → `wasi:http`, with host-mediated outbound HTTP and own-bucket
object-store access), raw UDP services with scale-to-zero ingress, the **managed database** (RhypeDB
— co-located or dedicated, with a TLS reach-plane, automatic + on-demand backups, a per-project
jkbase-Auth JWT issuer, and default-deny end-user rules), S3-compatible object storage, secrets,
custom domains, metering/quotas, and push-to-deploy are all live and proven on prod. Still to come:
a browser-facing WebSocket gateway for the managed database, a console rules editor, and TCP for raw
L4. The next infrastructure arc is the HA / multi-node cluster layer (the substrate seams are in
place for it).
