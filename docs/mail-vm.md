# Mail VMs: running them

For the operator. The design is [managed-mailboxes-design.md](managed-mailboxes-design.md) §3, the mail layer
[mail-layer.md](mail-layer.md), the ports clients use [mailbox-client-ports.md](mailbox-client-ports.md).

**No build runs one yet.** The switch is the name `mailboxes` in `SERVER_CAPABILITIES`
(`jkbase-common/src/needs.rs`); the PR that makes mailboxes work adds it.

## What must be there before the first one

| What | How |
|---|---|
| The jailer of the same Firecracker release, beside its binary | `<fc-dir>/release-v1.15.1-x86_64/jailer-v1.15.1-x86_64`, by `tools/fetch-firecracker.sh`; builds use it too |
| cgroup v2 with `cpu`, `memory` and `pids` handed down from the root | `cat /sys/fs/cgroup/cgroup.subtree_control`. The jailer makes `/sys/fs/cgroup/jkbase-mail` itself |
| uids and gids 200002 to 200254 used by nobody | Slot address `172.16.0.N` runs as 200000 + N. Look in `/etc/passwd`, `/etc/subuid`, `/etc/subgid` |
| `iptables` with the `mangle` table and conntrack, `ebtables` with `nat` | The fence is made with them, and no VM starts without it |
| Kernel, rootfs and layers that every user can read and only root can write, on the filesystem of `<data-dir>` | They are hard-linked into the jail. A start names the file that isn't |
| The mail layer in the store | `tools/ship-stalwart-layer.sh <host>`; `runtimes.stalwart` in `<data-dir>/baselayers/platform.json` |
| `JKBASE_MAIL_SOURCE_URL` | Where users get the source of the mail server that runs (design §8.4). Plain `https`. Without it no VM starts |
| `JKBASE_MAIL_VM_BUDGET_MIB` | Memory for all of them together, 640 for each. 0, the default, lets no project have mailboxes |

## Where things are

Under `<data-dir>/mail/`, where no version from before mailboxes looks:

| Path | What |
|---|---|
| `data-disks/<project>.mail.img` | The mail. Never mounted or read by the host |
| `data-disks/<project>.mail.mbx` | Whose it is: the `mbx_id`. A disk without one, or with another's, is neither booted nor deleted |
| `content-images/<project>.mail.ext4` | The VM's facts, the management secret among them, and its layers. root only |
| `snapshots/<project>.mail/` | Its memory while it sleeps |
| `run/<project>.mail/` | `console.log`, and what the next server needs to take the VM over |
| `jail/<firecracker>/<project>/` | Its chroot, only while it runs |

Its cgroup is `/sys/fs/cgroup/jkbase-mail/<project>`: 640 MiB without swap, one CPU, 32 processes.

## States

`GET /admin/mail/planes` shows each project's, with the reason of a failure; `GET /admin/mail/budget` the memory.

| State | Its VM |
|---|---|
| `starting` | Being made, or started cold for a larger disk or other facts. Clients hear "try again later" |
| `on` | Runs, or sleeps and is woken by a client |
| `failed` | Stopped. Tried again after 30 s, then twice as long each time, up to an hour; at once after a server restart. Keeps disk and memory |
| `off`, `revoked` | Stopped. The memory is given back once it is proven dead; the disk stays |
| deleted | VM, disk and all files go. Until they have, the project's next mailboxes wait |

A project over its monthly bandwidth cap has its mail VM put to sleep with the rest and its client sessions cut. No
client wakes it until the month turns or the cap is raised.

An existing VM keeps its layer. A new one in the store is for new VMs only.

## When one fails

1. The reason in `/admin/mail/planes`, then the log: `journalctl -u jkbase | grep -i 'mail'`.
2. `run/<project>.mail/console.log`: the guest's own words.

| It says | Then |
|---|---|
| `no mail layer in the layer store` | Ship one |
| `not enough room on the host` | A new disk needs its full size, beside what every other disk was promised and 10 GiB. One that can't grow goes on at its size |
| `the mail disk of … is of …`, `files of another mail VM` | The disk is another plane's, as after a restore of the control store. **Don't delete it before you know whose mail it is.** With the right store it works again by itself |
| `the mail disk of … is missing` | The plane was on and its disk is gone. It is not replaced by an empty one |
| `can't be proven dead` | A process in its cgroup survives SIGKILL, usually in disk I/O. Slot and disk stay taken. Look at `cgroup.procs` and its `stack` |
| `fence was incomplete; put back` | Somebody changed the host's rules. Find out who |
| `a mail VM's file no mailboxes are known for` | At a start: left alone for you to judge |

**Never** remove a disk or its `.mbx` file by hand while its project has mailboxes.

## Test on a machine of its own

`crates/jkbase-server/src/mail_vm/onbox.rs`: the whole life of a mail VM. Its header has the commands. It
refuses a machine with a jkbase on it.
