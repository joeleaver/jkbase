# Quotas and limits

Every project has limits on storage, bandwidth, build time and mail, and every account on how many projects it
has.

```bash
jkbase quota                          # this project's limits
jkbase usage                          # what it has used this month
jkbase quota --set-bandwidth-gib 20   # lower a cap (or raise it back, up to your default or grant)
jkbase account                        # your projects against your limit
```

Add `--project my-app` outside the project's directory.

## Per project

| Limit | Default | Who can raise it |
|---|---|---|
| Storage | 16 GiB | operator |
| Bandwidth per month | 100 GiB | operator |
| Build time per month | 1000 build-minutes | operator |
| Objects / buckets | 1,000,000 / 100 | operator |
| Mail sent per day (recipients) | 200 | operator |
| Mail waiting in the queue | 256 MiB | operator |
| Mail received per day (recipients) | 2,000 | operator |
| Slow storage tier | 0 (off) | operator |
| Public files address: requests a second / downloads at once | 500 / 1,024 | operator |
| Build VM: memory / time / CPUs | set by the server / 30 minutes / 4 | operator |
| CDN budget | 0 (not on the CDN) | operator |

As the owner you can lower a cap, and raise it again up to the platform default, or up to what the operator
granted you. An operator grant is a ceiling you can't go past; lowering below the default gives the grant up.
The last four rows are the operator's alone.

## What counts as storage

| Counts | Doesn't count |
|---|---|
| The live version of your deployment | Older versions kept for rollback |
| Data disks, **at their full size**: the app's, a dedicated database's, the mail disk | Sleep snapshots |
| Build caches and reusable build output | Managed database backups |
| Object storage, including unfinished multipart uploads | |

The limit is checked against disks at full size. What is **billed** is the blocks actually written
(`jkbase usage` shows both). Compressed copies of static files are billed but don't count against the limit.
See [Disks](disks.md) and [Object storage](object-storage.md).

**At the limit:**

- A deploy that would go over is refused and your current version keeps running. A deploy that doesn't grow an
  already-over project still ships. Build caches are dropped first if that makes it fit.
- A deploy asking for a data disk that doesn't fit is refused the same way.
- Object uploads fail with `507 QuotaExceeded` (overwriting a file with one no larger still works). Too many
  objects also gives 507; too many buckets gives `409`.

## What counts as bandwidth

| Counts | Shown, not counted | Counted elsewhere |
|---|---|---|
| Traffic to and from your VMs | Downloads through `storage.` | CDN traffic (the CDN budget) |
| Static files and public files served without a VM | | |
| Mail your app sends | | |

**At the limit:** every VM of the project is put to sleep (a dedicated database included) and database
connections and mail sessions end. Visitors can't wake it, public and static files stop downloading, and
deploys, git pushes, rollbacks, restarts and database operations are refused (`402`). It lifts when the month
turns (UTC), or at once when the cap is raised.

## Build time

A build-minute is wall-clock time of a build VM. Each server or function builds in its own VM, so three targets
running for two minutes use six minutes. At the limit, new builds are refused until the month turns.

The operator can give one project a bigger build VM:

```bash
jkbase quota --project my-app --set-build-mem-mib 16384   # 1024 to 32768 MiB; 0 = server default
jkbase quota --project my-app --set-build-timeout 3600    # 1800 to 3600 seconds
jkbase quota --project my-app --set-build-vcpus 8         # 1 to 16
```

The longer timeout applies to the compile step only; fetching dependencies is limited to 10 minutes. All builds
share a memory budget on the server, so a build may wait for its turn; one that can't get memory within 2 hours
fails with "capacity busy". See [Deploying](deploying.md).

## Mail

- A new sender starts at 200 recipients a day. If the operator raised your ceiling, the daily limit doubles
  after each clean week until it reaches it.
- At most 20 messages a minute. Past either limit the send API answers `429`.
- Incoming mail past the daily limit is deferred, so the sender tries again later.
- Mail people send from their [mailboxes](mailboxes.md) is counted apart, with the same daily limit.

Message sizes and the other mail limits are in [sending](sending-mail.md), [receiving](receiving-mail.md) and
[mailboxes](mailboxes.md).

## Other limits

| | |
|---|---|
| Upload for a deploy or build | 2 GiB |
| Deployments kept per project | 10 |
| Access keys / database keys / auth keys / mail keys | 25 each |
| Public UDP ports | 5 |
| Mailboxes | 10 by default; the operator can allow up to 200 |
| Managed database backups kept | the newest 14 good ones |
| Off-server backups | twice your storage quota and object count, over all your projects ([backups](backups.md)) |

## CDN and disk backups

Two things are paid separately: the [CDN](public-files.md) has its own budget, which the operator sets, and it
stops serving when the budget is used up (the figures run behind, so it isn't an exact stop). [Disk
backups](disks.md) are billed per GB in use.

## Accounts

- An account can have **20 projects**. Every project counts: running, asleep, never deployed, or being
  deleted. Over the limit you can't create more; the ones you have keep working. Only the operator raises it:
  `jkbase account --id <account> --set-max-projects <n>`.
- Signing up is limited to 10 new accounts an hour and 20 a day from one address, and 30 an hour and 100 a
  day on the whole platform. Signing in isn't affected.

## Seeing usage

`jkbase usage` shows CPU, bandwidth, storage and build-minutes for the month; `jkbase quota` shows the limits.
The console's **Usage** tab shows CPU, and bandwidth and storage against their caps, but not build-minutes or
object counts.

## What isn't there

- No paid tiers to buy and no self-service raise: ask the operator.
- No limit on downloads through `storage.` yet (they are counted and shown only).
- No alerts when you near a limit, apart from the CDN and off-server backup warnings.
