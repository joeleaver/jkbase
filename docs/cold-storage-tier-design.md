# Slow storage tier: where cheap bytes live, and how jkbase fronts them

Status: **proposal, nothing built, no account opened.** Waiting on the decisions in
[Decisions](#decisions-for-joe). All prices were read from the providers' own pages or price APIs on
2026-12-17 and exclude tax. They will drift, so check them again before signing up.

## Decided

Joe, 2026-12-17: **one remote copy is fine for now. Customer prices, when we get there, assume at least two.
Having everything at OVH is acceptable.**

## Recommendation

**Everything at OVH, in its Infrequent Access class**, encrypted by us before it leaves the host. It costs about
**$4.06 per TB per month** with no base fee, and reads start in milliseconds. Reading data back costs $4.06 per TB, and every object
is billed for at least 30 days.

- **Now: one copy of our backups, in OVH Toronto.** The server is in OVH Beauharnois, near Montreal, so a fire or flood at
  one site can't take both the data and its backup. Toronto has the same class, and OVH lists one price for all single-site regions.
- **Later, when customers store files: two copies**, the working one at Beauharnois next to the server and the second in Toronto.

| Stored | Now: one copy | Later: two copies |
|---|---|---|
| 100 GB | **$0.41** | $0.83 |
| 1 TB | **$4** | $8 |
| 10 TB | **$41** | $83 |
| 100 TB | **$414** | $828 |

(Dollars per month, backup-like use; see [Costs](#what-it-costs).)

**The risk that remains is the account.** If OVH closed or suspended ours, the server and every copy would go
together. Joe accepts that for now. It matters more once strangers' files are stored, because their content is the likeliest
cause. Keeping those in a separate OVH project or account, and copying to a second company, are the fixes.
Backblaze B2 ($6.95 per TB, Toronto, can lock files) and MEGA S4 ($16 base, then $3.74 per TB, Montreal, can't) are both ready choices,
and adding one is configuration plus a one-time copy.

**One tier serves all three uses.** Backups, the customer tier and the future sync app can all sit
on it, because it answers in milliseconds. The sync app also needs a cache of recently used files
on our own disk. Tape-style archives (OVH Cold Archive, Glacier Deep Archive) are cheaper per TB but
take hours to answer, so only a separate, later "archive" product could use them.

**Start with backups.** They need no customer-visible work, they are what mail is waiting for, and
they prove the encryption and the remote path before any customer's only copy depends on them.

## The three uses

| | Backups | Customer slow tier | Sync app (later) |
|---|---|---|---|
| Written | nightly, large files | once, any size | constantly, many small files |
| Read | almost never, then all at once | rarely | often, mostly recent files |
| Answer time needed | minutes | under a second | under a second; recent files instantly |
| Is ours the only copy? | no, live data is on the host | **yes** | partly, devices hold some |
| Overwritten or deleted early | by our retention rule | whenever the customer likes | often |

## What it costs

### Assumptions

These are assumptions, not measurements. TB is decimal (931.3 GiB), amounts are US dollars, and
currencies are converted at the Bank of Canada's 2026-12-16 rates (USD/CAD 1.4470, EUR/CAD 1.5456).

| Per month, as a share of what is stored | Backup | Archive | Sync |
|---|---|---|---|
| New data written | 100% | 5% | 15% |
| Read back | 2% | 1% | 50% |
| Deleted young | 100%, aged 30 days | none | 10%, aged 10 days |
| Average stored piece | 64 MB | 64 MB | 4 MB |

"Backup" is a full copy every night, kept 30 days. "Deleted young" matters because several providers bill a minimum time. "Sync" assumes our own cache
does not absorb any reads, which is the pessimistic case.

### Hosted storage, one copy, per month

| | Backup 1 / 10 / 100 TB | Archive 1 / 10 / 100 TB | Sync 1 / 10 / 100 TB | Minimum time |
|---|---|---|---|---|
| **OVH Infrequent Access, 1 site** | 4 / 41 / 414 | 4 / 41 / 410 | 6 / 64 / 636 | 30 days |
| **MEGA S4** | 16 / 42 / 379 | 16 / 42 / 379 | 16 / 42 / 379 | none |
| Hetzner Storage Box (not S3) | 3 / 22 / 217 | 3 / 22 / 217 | 3 / 22 / 217 | none |
| OVH Standard, 1 site | 8 / 76 / 755 | 8 / 76 / 755 | 8 / 76 / 755 | none |
| iDrive e2 (resale barred) | 6 / 60 / 600 | 6 / 60 / 600 | 6 / 60 / 600 | none found |
| Hetzner Object Storage | 7 / 68 / 679 | 7 / 68 / 679 | 7 / 68 / 679 | none found |
| Backblaze B2 | 7 / 70 / 695 | 7 / 70 / 695 | 7 / 70 / 695 | none |
| Storj Standard | 7 / 71 / 714 | 7 / 71 / 707 | 11 / 110 / 1,097 | 30 days |
| Scaleway One Zone | 9 / 87 / 878 | 9 / 86 / 868 | 13 / 138 / 1,391 | not checked |
| Wasabi | 24 / 240 / 2,397 | 8 / 80 / 799 | 10 / 101 / 1,012 | 90 days |
| Cloudflare R2 Standard | 15 / 151 / 1,507 | 15 / 150 / 1,500 | 15 / 152 / 1,521 | none |
| AWS S3 Standard | 22 / 223 / 2,309 | 21 / 214 / 2,217 | 55 / 627 / 6,167 | none |
| *Hours to answer:* | | | | |
| OVH Cold Archive (Paris) | 11 / 113 / 1,128 | 2 / 20 / 197 | unsuitable | 180 days |
| Scaleway Glacier | 3 / 30 / 303 | 3 / 28 / 282 | unsuitable | not checked |
| AWS Glacier Deep Archive | 7 / 75 / 829 | 1 / 12 / 192 | unsuitable | 180 days |

Cloudflare's price goes up to $0.0185/GB-month for new subscriptions on 2027-01-01, and for existing
ones on 2027-03-15, which makes R2 about 23% dearer than shown. AWS Glacier Instant Retrieval costs
about $128 for 10 TB of backups, including its 90-day minimum, reads and egress.

### Getting everything back

Restoring 10 TB once: MEGA S4 and B2 **$0**, OVH Infrequent Access **$41**, OVH Cold Archive about
**$133** (including a week of the restored copy), AWS Deep Archive about **$850–1,015**, of which
about $830 is AWS egress.

### What the numbers say

- **OVH Cold Archive and AWS Glacier lose on nightly backups.** Their 90 to 180-day minimums bill each nightly
  copy for months after it is deleted. (Scaleway Glacier looks cheaper, but I haven't checked its minimum.)
- **On OVH, data deleted before day 16 is cheaper in Standard.** Infrequent Access is billed for 30 days whatever
  happens. Today's database backups keep the newest 14 (`DB_BACKUP_KEEP`), so a nightly backup would
  live 14 days and be billed for 30. **Keep 30 days instead:** it costs the same. The last good backup stays
  however old it is (see [Pruning](#pruning)).
- **Infrequent Access beats OVH Standard until about 86% of the stored data is read each month**
  (before early-deletion charges). The sync app should stay under that once recent files are cached.
- **Below about 2.3 TB, B2 is cheaper than MEGA's €15 base.** Above that MEGA is cheaper, by about $27 a
  month at 10 TB.
- **Request fees and small files barely matter here.** OVH and MEGA charge nothing per request, and
  I found no minimum billed object size at either. No file-packing is needed to control cost.

## The options

### OVH, where the server already is

Our server's address is in OVH's Beauharnois data centre. OVH offers, with the prices from its
international price book:

| | $/GiB-month | About per TB | Reads | At Beauharnois? |
|---|---|---|---|---|
| Standard, 1 site | 0.00811 | $7.55 | free | yes, and Toronto |
| **Infrequent Access, 1 site** | 0.00436 | **$4.06** | $4.06/TB | **yes, and Toronto** |
| Active Archive, 3 sites | 0.00532 | $4.96 | $19.74/TB | no (Paris, Milan) |
| Cold Archive (tape, 4 sites) | 0.00197 | $1.84 | $9.89/TB, up to 48 h | no (Paris) |
| Backup Storage | 500 GB included with a dedicated server | – | FTP, NFS or CIFS | same account |

- The Canadian price book is a little lower: CA$0.00584/GiB, about US$3.76/TB for Infrequent Access.
  Which one applies depends on the OVH account.
- **Durability:** data is erasure-coded across servers, but **inside one data centre**. OVH says
  losing that data centre can lose the data. Its terms make the customer responsible for keeping
  copies "geographically distant and outside the Services". Toronto is far enough away, but still inside OVH's services, so it meets only the first half.
- **Account closure:** content is deleted irreversibly when a service ends. A suspension alone
  doesn't delete it. Suspension can be immediate for illegal content or a third-party complaint,
  which is the main risk of storing customers' files in the account that runs production.
- **Reselling:** allowed. The terms cover using the service on behalf of third parties, provided we
  pass OVH's conditions on to them and have them accept those. Our own terms must do that.
- **Limits:** 300 writes/s and 900 reads/s per bucket by default, so we spread segments over several buckets.
- **The free 500 GB Backup Storage** could hold an early copy, but it has the same account and
  failure risks as the server, and it isn't S3. Not worth a separate code path.

### MEGA S4, a possible extra copy later

S3-compatible, with a Montreal endpoint, and it claims eleven nines of durability. It allows us to
authorise our own end users, and its provider FAQ says S4 can be the backend for our own service.
Its general terms bar reselling without written consent, and handling takedowns ourselves needs a
written "Service Provider Exception". **Joe should get that consent in writing before customer data
goes there.** Backups of our own platform don't need it.

Two weaknesses. Its terms let it suspend or end an account at once for a breach, or the service with
30 days' notice, so it must never hold an only copy. And its API list marks **object lock (files that
can't be deleted) as unsupported**. The OVH copy has to provide that protection.

### The others

| | Assessment |
|---|---|
| **Backblaze B2** | **The best choice if we ever want a copy outside OVH.** Toronto region at the same price, free object lock, no minimums, free egress to 3×, a reseller programme, and usually 30 days to fix a breach, though it may suspend at once over illegal or banned files. About 65% dearer than MEGA at 10 TB. |
| **Hetzner Storage Box** | Cheapest of all at about $2.17/TB, and reselling is allowed. But no S3, 10 connections, one machine per box ("not mirrored onto other servers"), and across the Atlantic. Saves about $19 a month at 10 TB and $197 at 100 TB, so worth another look at that size. |
| **Hetzner Object Storage** | Dearer than OVH, Europe only, 64 KB minimum object. |
| **iDrive e2** | Terms forbid reselling outside a separate programme. |
| **Wasabi** | 90-day minimum, resale only for authorised partners on reserved capacity, and monthly egress must stay under what is stored. |
| **Cloudflare R2** | Egress is free, but storage is 3.7× OVH's and rising. |
| **Storj** | Charges $7/TB to read. Reselling requires partner status. |
| **Scaleway** | Dearer than OVH, Europe only. Terms not checked. |
| **AWS** | Egress at up to $0.09/GB makes every read through us expensive. |

Geyser (hosted tape), Google and Oracle archives were looked at, but I couldn't verify a complete
price for them, so they aren't compared.

### Running our own

| | Per month | Raw | Usable | Per usable TB |
|---|---|---|---|---|
| 3 × OVH RISE-STOR, 8×14 TB, Beauharnois | $738 | 336 TB | about 90 TB | $8.20 |
| 1 × Hetzner SX135, 8×22 TB, two-disk parity | $480 | 176 TB | about 105 TB | $4.55 |

Usable space is raw space after redundancy, filled to 80%. The OVH row keeps three copies, as Garage
does by default; setup fees are extra. Three boxes at one site still aren't a second site. At 100 TB
this costs nearly twice as much as OVH Infrequent Access, before anyone replaces a disk at night.
**Renting wins at every size studied.** Look again past 100 TB, with erasure coding, which Garage
doesn't offer. OVH's cheaper KS-STOR and SYS-STOR ranges weren't orderable at Beauharnois.

## How it plugs in

Backups and customer objects use different existing seams and stay apart, as
[storage-scale-out-design.md](storage-scale-out-design.md) decided. Nothing in jkbase's control plane
reads from remote storage in order to run.

### Backups: the substrate `BlobStore`

`S3CompatBlobStore` already streams whole files to any S3 endpoint. Two wrappers go around it:

- `EncryptedBlobStore` compresses, then encrypts per project. Remote names are random, with no
  project id or database name in them.
- `MirroredBlobStore` writes to a list of providers: **one today**, more later. A backup counts as done only when
  every one of them has it, and each failing side is retried and reported separately. It isn't needed until the second copy.

Below, "every copy" means every provider configured at the time.

What must be backed up, or a restore of the host isn't possible:

1. managed databases (today's tars, which currently sit on the same disks as the databases);
2. mail, from its tree snapshot and then the body files it names (managed-mail design, §12.1.1);
3. tenant data disks (Step 3 of the scale-out design);
4. **customers' ordinary files**, the object-store segments on our own disk. A segment never changes once written,
   so each is copied once, soon after upload, and its backup is removed 30 days after the customer deletes it;
5. **each project's object index**, after the segments it names. Without the index no segment can be
   matched to a file, so losing it loses every object even with every copy intact;
6. **the control store**, including the encryption keys (see below). Remote names
   are random and the catalogue of backups lives here, so it goes last in each round, after the
   backups it lists, and under a fixed, findable name.

The index and the control store are copied hourly when changed. Locking every hourly copy for 30 days would keep up to
720 of each, so hourly copies use OVH Standard (no minimum) with a 2-day lock, and one a day
goes to Infrequent Access with the 30-day lock.

**Protection against a break-in or our own bug:** the Toronto bucket uses object lock in **Compliance mode** for
30 days, the same as we keep backups, so even the host's own credentials can't delete a recent one. (Governance
mode can be bypassed by a credential with that permission.) It costs almost nothing, because the 30 days are billed anyway. It needs versioning, so pruning
must delete each version by its id. Locked copies can't be cleaned up early, so on-demand backups need a daily
limit per tenant, or a hostile one could fill the bucket. The host's credential should only be able to add and read files.
An intruder could still add a newer, bad version under the same name, so a restore must be able to pick an older one.

<a id="pruning"></a>**Pruning and lock renewal** run off the host, with their own credential, as a small scheduled job. Where it
runs is settled in step 2 of the order of work. Its rules:

- Delete only what is past its retention and unlocked.
- **Never delete the newest complete backup of anything**, or the newest one that passed a restore check, whatever its age.
  A database whose backups have failed for a month, or an idle project, keeps its last good copy. Today's code
  has this property because it counts complete backups and ignores their age (`prune_db_backups`).
- Extend the lock on those kept backups, and on segments still in use, before it runs out. Otherwise they would be
  the easiest ones to destroy.
- Alert when a backup that should have been made is more than two days old, and when this job itself hasn't run.

**A backup isn't real until it has been restored.** A monthly job restores one random backup from
every copy and checks it. Mail's go-live needs one full restore done by hand first.

### Customer objects: `SegmentStore`

This is Step 2 of the scale-out design, plus a notion of tier:

- `RemoteSegments` implements the existing trait (`create`, `read` by range, `delete`,
  `import_file`) and refuses an endpoint that resolves to our own `storage.` host.
- `SegRef` is `{id, size}` today. It gains a `tier` field (missing means local), and the `garbage`
  rows gain the tier and the write time. Segments are immutable, so moving an object means copying
  it and switching its manifest in one index transaction.
- **An upload always lands on local disk first.** A background mover encrypts the segment, writes it
  to every copy, and checks sizes and checksums. It records a `pending` row *before* the first remote
  byte, so a crash leaves something to sweep. It switches the manifest only if the object hasn't changed
  meanwhile, so it can't undo a customer's overwrite. The local copy is freed only after **an index
  backup that includes the move**, and the control-store backup that lists it, are in every copy. With two copies configured, an object is never "in the slow tier" with fewer than two copies, and making the second
  from the local file also avoids OVH's read fee.
- If the mover falls behind, a per-project cap on waiting bytes refuses new slow uploads with a
  retryable error. Otherwise an outage at a provider would fill our disk.
- Reads go to Beauharnois, and to the second copy if that fails. Every byte passes through our server, so its network
  link and disks are shared with everything else. The mover and cache run at idle disk priority.
- Any other S3 provider is a config change. **Replacing** one is a re-copy from the other: about
  $4/TB to read it out of OVH.

### What the sync app adds

A bounded cache of recent segments on our disk, kept as ciphertext. Nothing else in the tier changes.
The app would split files into pieces of about 4 MB and deduplicate only **within one project**, never
across projects, because that would let one tenant test whether another holds a file.

## What customers see

- **A "slow" class per object**, next to the default. It is set on upload with the standard S3 header
  `x-amz-storage-class: STANDARD_IA`, so existing S3 tools work. A bucket can also default to slow, or
  move objects there after N days. Both are in the console and CLI.
- **How slow:** usually a fraction of a second longer to the first byte, then normal speed. No "restore
  request" and no waiting hours. This is an expectation to measure in the trial, not a promise yet.
- **Moving back** is a button or a copy onto itself. The S3 copy operation doesn't exist in our store
  yet, so it has to be added.
- **Price, proposed: $0.012 per GB-month ($12/TB)**, 30-day minimum per object, with monthly
  reads of up to half of what is stored included, then $0.01/GB. As decided, this is
  priced for two copies, even if we start with one. Two OVH copies cost
  about $8.12/TB, or $10.15 if every customer uses the whole read allowance. R2's equivalent is $10/TB plus $10/TB read, and
  B2 is $6.95/TB, so we'd be selling convenience, not the lowest price.
- **What we promise:** encrypted, and the number of copies we really keep. If the tier launches with one copy, we say so; we
  don't advertise two until there are two. **What we must say plainly:** deleting
  is final, and this is not a backup of itself.

## Encryption and keys

- Every project gets its own random 256-bit data key. Each segment or backup gets a key derived from it and the segment's
  random id. Data is sealed in fixed-size chunks (64 KiB), so a ranged read fetches only the chunks it needs.
- The segment id, chunk number and "last chunk" mark are authenticated. A provider can't swap, reorder
  or cut short data without the read failing. A failed check is an error and tries the other copy, never returns bad bytes.
- Each project key is stored in the control store **wrapped twice**: by a host key in a separate root-only file, for daily
  use, and to a **recovery key** whose private half is never on the server. Joe keeps that half offline, in two places.
  The control store has no encryption of its own today, so this is new work.
- **If the host dies, the keys must not die with it.** The host key file dies with the host. The control-store
  backup is itself encrypted to the recovery key, so that key alone opens the backup and every project key in it.
  Losing both the host and the recovery key loses everything.
- **No key is used before it is safe.** A new project key must be confirmed in every off-host copy
  before it encrypts anything we send away. Otherwise a host that died an hour later would leave unreadable copies.
- We hold the keys, so this protects against the providers, not against us. Customers who want secrecy
  from jkbase must encrypt before uploading.

## Metering, quota and money

Today `dir_bytes` and `project_reserved_bytes` measure directories. Remote bytes aren't in any
directory, so the index keeps a running total per tier, updated in the same transaction as the manifest.

- **A separate quota, `slow_storage_bytes_max`**, so slow storage can be generous without raising the
  limit on our own disk.
- **Early deletion counts.** A hostile tenant who overwrites the same file all month stores almost
  nothing but makes us pay 30 days for every version. At a full 1 Gbps that is 324 TB, about $1,300 a
  month for each copy. So a deleted slow object keeps counting toward both the quota and the bill until day 30.
- **The quota and that 30-day tail belong to the tenant, not only the project.** Otherwise a tenant could fill a
  project, delete it, create another and repeat, and each round would cost us 30 days of storage. With a
  per-tenant limit that outlives its projects, our worst case is that limit times the price, per account. Sign-up
  limits have to bound the number of accounts. This needs a per-tenant ledger of early deletions (size, write
  time), because the project's own totals go when the project does.
- **Reads are metered as bytes fetched from the provider**, not bytes sent to the client. Otherwise many
  tiny ranged reads would cost us more than we count. Past a monthly cap, reads are refused until it
  resets, the same way the bandwidth quota works.
- The providers' own usage figures are compared with our totals daily. A gap means leaked segments or a
  metering bug.

## Deletion

- Deleting an object removes it from the index at once, and the existing sweeper then deletes the
  segment in every copy. A row stays in `garbage` until **all** confirm, so a provider outage can't leak bytes.
- **Deleting a project must not lose that list.** `garbage` lives in the project's index, which project deletion
  removes along with its directory. So first every remote segment id (live, pending and garbage) moves
  to a deletion queue in the control store that outlives the project, and only then is the directory removed. The
  project's mover stops first, or an upload in flight could land after its delete. The boot-time clean-up of
  unregistered projects and the purge that runs when a project is created must do the same. If the handover fails, they keep the directory. Without this we would pay for unreadable bytes forever.
- If MEGA is ever used, it removes deleted files at its next purge, not at once. What remains is ciphertext.
- Deleting a project also destroys its data key, which makes every remaining remote copy unreadable.
  The key survives in control-store backups, and the project's own locked backups survive too, until they expire.
  The privacy text should say "gone within about 30 days".

## Abuse

Cheap storage with sharing attracts pirated files and worse, and the providers can suspend **us** for
it. Encryption means they can't scan the content, but complaints about a link still reach us.

- **No public access to slow objects.** Our store has no anonymous reads today. Only signed links
  work, and links to slow objects get a short maximum life and a per-project read cap.
- **Keep customer data away from production's account.** Use a separate OVH account for the tier if OVH
  allows it, or at least a separate project, so a complaint can't stop the main server.
- Small default quota for new projects, raised by request.
- A takedown route: an abuse address, a way to freeze one object or project, a log of actions, and
  repeat offenders removed. The published acceptable-use page bans illegal content in general, but
  needs copyright, abuse material and file-sharing rules before launch.
- **The sync app makes this much bigger**, because sharing is its purpose. Public links, scanning of
  shared files and legal duties to report need their own design and legal advice before it launches.

## If something goes wrong

| | Backups now (one copy, Toronto) | Customer slow objects (two copies) |
|---|---|---|
| OVH loses Beauharnois | Restore from Toronto to a new server | Served from Toronto once a server is rebuilt |
| OVH loses Toronto | **No backup until re-made**, but live data is intact | Served from Beauharnois. Re-copy, $4/TB |
| OVH closes the account | **Lost, with the server** (accepted for now) | **Lost**, unless a second company holds a copy |
| Our server is broken into | Locked backups survive 30 days | Attacker can delete objects. **Not protected** |
| The OVH account login is stolen | Object lock stops file deletion, but closing the account is untested. Use two-factor login | **Not protected** |
| A bug deletes segments | Locked backups survive | **Not protected**, so deletion code needs the strictest review |
| The index is lost | – | Restore the index backup. Objects written since it are lost. Objects moved since it are still on local disk |

With only one copy of customer objects, losing that one site would lose them.

That is why index backups run hourly when the index has changed. Until a new file's segment has been copied to Toronto, it exists
only on our server.

## Order of work

1. **Trial** (after Joe turns on Object Storage in the OVH account): measure speed from the
   server, a server, a restore, object lock on Infrequent Access in Toronto, extending a lock, and an add-and-read-only
   credential. Synthetic data only.
2. **Backups off the server**, one copy: the encrypting wrapper, keys and recovery key, databases, object indexes and control
   store, the off-host pruning job, then mail. One full restore by hand. *This unblocks real mail.* Customers' ordinary files follow on
   the same path; until then they have no backup, as today.
3. **Customer slow tier**: `RemoteSegments`, tiers in the index, mover, metering, quota, console and CLI,
   terms. Private first, then public.
4. **Tenant data-disk backups**, on the same path as step 2.
5. **Sync app**: its own design.

Steps 2 and 3 change the host's security boundary, so each gets the usual adversarial review.

## Decisions for Joe

Decided: OVH for everything, one remote copy now, and customer prices that assume at least two.

**Needed to start backups**

1. **The account.** Will you turn on Object Storage in a separate OVH project and make a bucket in Toronto?
2. **The recovery key.** Where will you keep the two offline copies?
3. **Keep backups 30 days** instead of the newest 14? Recommended; OVH charges the same.

**Can wait for the customer tier**

4. **The customer price.** Is $12/TB right? Two copies cost $8.12 to $10.15.
5. **A copy outside OVH** before strangers' files arrive, or only separate OVH accounts?
6. **Abuse.** Signed links only and small default quotas at first?

## Not verified

- Real speed from our server to OVH storage, in either region. Nothing was tested.
- That Toronto costs the same as Beauharnois. OVH's price page shows one price for single-site regions and no regional differences.
- The price of MEGA's smaller plan (up to 750 GB), which might lower the starting cost. Its rate limits, and whether its
  access policies can express "add but never delete".
- Which OVH price book and entity applies to our account, and whether OVH allows a second account.
- The price of OVH's larger Backup Storage, Hetzner's server auction, and Scaleway's terms.
- How fast storage will grow. On 2026-12-17 the server held about 43 GB worth backing up: 19 GB of database backups
  (up to 14 nights), 14 GB of data disks and 10 GB of customer objects. One copy costs about $0.20 a month. Thirty
  nightly full copies of the databases and data disks would be roughly 485 GB, about $2 a month.

## Sources

All read 2026-12-17.

- OVH: [prices](https://www.ovhcloud.com/en/public-cloud/prices/),
  [Canadian prices](https://www.ovhcloud.com/en-ca/public-cloud/prices/),
  [general terms](https://contract.eu.ovhapis.com/1.0/pdf/contrat_genServices-ca.pdf) (§3.6, 6.3–6.5, 10.4, 10.7),
  [Public Cloud conditions](https://contract.eu.ovhapis.com/1.0/pdf/Conditions_particulieres_OVH_Stack-ca.pdf).
  Storage servers: OVH's public order catalogue API
  ([eco range](https://ca.api.ovh.com/1.0/order/catalog/public/eco?ovhSubsidiary=CA)).
  Regions, limits and object lock: OVH's [documentation](https://docs.ovhcloud.com/en/guides/storage-and-backup/object-storage/).
- MEGA: [S4](https://mega.io/objectstorage), [terms](https://mega.io/terms), [service providers](https://mega.io/s4-msp),
  [API list](https://github.com/meganz/s4-specs).
- [Backblaze B2](https://www.backblaze.com/cloud-storage/pricing), its [regions](https://www.backblaze.com/docs/cloud-storage-data-regions)
  and [object lock](https://www.backblaze.com/docs/cloud-storage-object-lock),
  [Wasabi](https://wasabi.com/pricing) and its [FAQ](https://wasabi.com/pricing/faq),
  [iDrive e2](https://www.idrive.com/s3-storage-e2/pricing),
  [Cloudflare R2](https://developers.cloudflare.com/r2/pricing/),
  [Storj](https://www.storj.io/pricing/), [Scaleway](https://www.scaleway.com/en/pricing/storage/).
- Hetzner: [Storage Box](https://www.hetzner.com/storage/storage-box/),
  [Object Storage](https://www.hetzner.com/storage/object-storage/),
  [SX servers](https://www.hetzner.com/dedicated-rootserver/matrix-sx/),
  [terms](https://www.hetzner.com/legal/terms-and-conditions/).
- AWS: [S3 pricing](https://aws.amazon.com/s3/pricing/) and the public AWS Price List API (us-east-1).
- Exchange rates: [Bank of Canada](https://www.bankofcanada.ca/rates/exchange/).
