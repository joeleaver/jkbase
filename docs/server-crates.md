# The crates `jkbase-server` is made of

Read before adding a module to `jkbase-server`, or a dependency between the crates below.

`jkbase-server` was one crate of 159,000 lines that depends on nearly every other, so any change
rebuilt and retested all of it. It is being cut into parts that compile and test alone.

**Dependencies point one way: down this list.** Only `jkbase-server` knows all the parts, and wires
them together at boot.

| Crate | What it is | Knows |
|---|---|---|
| `jkbase-server` | boot, the VMs of projects and databases, deploys, metering, shutdown | all below |
| `jkbase-offsite` | off-host backups, the four `restore-*` commands, the local store of database backups | `storage`, `mail-disk`, `layer-plan` |
| `jkbase-build` | builds: one ephemeral VM per target, its caches, and what a build may use of the host | `egress`, `layer-plan` |
| `jkbase-egress` | a build VM's way out: the default-deny proxies, the package mirror and its CA (P0-1) | leaves |
| `jkbase-storage` | the object-store service, the slow tier's remote side, the ledger of files sent off-host | leaves |
| `jkbase-mail-disk` | whose a mail disk is, and how its restore stands (P0-MBX-HOST, P0-MBX-RESTORE) | leaves |
| `jkbase-layer-plan` | which images a VM boots, the metadata image that says so, and which layers a mail VM may run | leaves |
| `jkbase-supervise` | background loops that are restarted when they die | nothing |
| `jkbase-secret-file` | reading secrets and key pairs from root-only files | nothing |
| `jkbase-test-log` | for tests only: what was logged, caught | nothing |

To come: the mail VMs (`mail_vm`).

**What cuts the cycles:**

- `offsite` asks for disks through its trait `Devices`, and for the end of a VM through `Holders`. The
  server implements both; `offsite` knows no Firecracker.
- Deleting a project's files must count what was sent of them first (P0-LED-2). So the ledger is in
  `jkbase-storage`, below both who sends and who deletes: the order can't depend on wiring.
- A restore marks a mail disk and the mail VM obeys the mark. Both know `jkbase-mail-disk`, not each other.

**Rules:**

- A part never depends on `jkbase-server` or on a part above it. If it needs something from there, it
  states a small trait for it, or the thing moves to the crate whose subject it is.
- No crate for leftovers ("common", "util"). A crate has one subject, which its first line says.
- A crate's name starts with `jkbase-`: `tools/backup-watch/watch.py` reads only log lines whose target
  starts with `jkbase_`, and would never report the errors of any other.
- `pub` only for what another crate uses; everything else stays `pub(crate)` or less.
- Test rigs that another crate's tests need are behind the feature `test-support`, which only
  `[dev-dependencies]` turn on. On-box tests that need the server's VMs stay in `jkbase-server`; the builds' own are in
  `jkbase-build`, and `tools/dev test` runs both.
