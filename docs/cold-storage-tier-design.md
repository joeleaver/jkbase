# Slow storage tier: where cheap bytes live, and how jkbase fronts them

Status: **backups being built** (encryption and keys #186, the S3 client #190, the copy format #192, sending files #212, nightly and hourly index copies). Storage trials ran in OVH Virginia on 2026-12-17 ([results](#trial-results)). Everything needed to
build backups is decided; what the customer tier still needs is in [Decisions](#decisions-for-joe). All prices were read from the providers' own pages or price APIs on
2026-12-17 and exclude tax. They will drift, so check them again before signing up.

## Decided

Joe, 2026-12-17: **one remote copy is fine for now. Customer prices, when we get there, assume at least two.
Having everything at OVH is acceptable. Backups go to OVH Virginia.**

Joe, 2026-12-18, for the customer slow tier:

- **One copy, in Virginia (`us-east-va`), for now. The copy list is config; a second region comes later.**
  The code moves every object to every configured target, so adding Oregon is a config change plus a one-time copy.
- **The risk customers carry:** one provider copy. The local copy is kept until the index backup that records the move
  is confirmed, and freed only after the remote copy answers for its exact version at the sealed size. A copy found missing
  before that puts the object back on its local copy. **After the local copy is freed, a provider loss of the object is
  a data loss.** A read of a lost object fails with an error, never empty or partial bytes.
- **The price:** $12 per TB-month stored, reads $10 per TB, a TB (10^12 bytes) everywhere, the provider's 30-day minimum per object passed through.
- **No separate OVH account.** Customer slow-tier files use the existing account. Public launch is gated only on the
  full on-server trial passing.
- **Isolation inside the account:** customer slow-tier buckets are separate from backup buckets, and S3 keys are
  narrowly scoped. No S3 key can reach both backups and customer data: every backup S3 user (including the one named
  "owner") is scoped to its own bucket and gets 403 on `jkb-slow-*`. The slow-tier user is scoped to `jkb-slow-dev-use` only.
  **The residual risk is the OVH API credential and the OVH account login.** Either can rewrite any S3 user's policy or
  create users, so either can reach both. That credential lives only on the dev box and never goes on the server.

## Recommendation

**Everything at OVH, in its Infrequent Access class**, encrypted by us before it leaves the host. It costs about
**$4.06 per TB per month** with no base fee, and small reads usually start in 0.1 to 0.2 seconds. Reading data back costs $4.06 per TB, and every object
is billed for at least 30 days.

- **Now: one copy of our backups, in OVH Virginia.** The server is in OVH Beauharnois, near Montreal, so a fire or flood at
  one site can't take both the data and its backup. Our OVH account is a US one, which offers Virginia and Oregon but not Toronto or Beauharnois. OVH's US price page lists
  the same price.
- **Later, when customers store files: two copies**, the working one in Virginia, about 14 ms from the server, and the second in Oregon, about 62 ms.
- If the server itself ever moves to Virginia, backups must go to Oregon instead, so one site can't take both.

| Stored | Now: one copy | Later: two copies |
|---|---|---|
| 100 GB | **$0.41** | $0.83 |
| 1 TB | **$4** | $8 |
| 10 TB | **$41** | $83 |
| 100 TB | **$414** | $828 |

(Dollars per month, backup-like use; see [Costs](#what-it-costs). Checking backups weekly adds about $0.50 per TB.)

**The risk that remains is the account.** If OVH closed or suspended ours, the server and every copy would go
together. Joe accepts that for now. It matters more once strangers' files are stored, because their content is the likeliest
cause. Keeping those in a separate OVH project or account, and copying to a second company, are the fixes.
Backblaze B2 ($6.95 per TB, Toronto, can lock files) and MEGA S4 ($16 base, then $3.74 per TB, Montreal, can't) are both ready choices,
and adding one is configuration plus a one-time copy.

**One tier serves all three uses.** Backups, the customer tier and the future sync app can all sit
on it, because it answers in well under a second, usually. The sync app also needs a cache of recently used files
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
does not absorb any reads, which is the pessimistic case. The tables below assume 2% of backups are read back. Checking one nightly copy a week
reads about 14%, which adds about $0.50 per TB at OVH and nothing at MEGA or B2.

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
  live 14 days and be billed for 30. **Keep 30 days instead:** it costs the same. The last good copy stays
  however old it is (see [The life of a copy](#the-life-of-a-copy)).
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

| | $/GiB-month | About per TB | Reads | On our US account? |
|---|---|---|---|---|
| Standard, 1 site | 0.00811 | $7.55 | free | yes, Virginia and Oregon |
| **Infrequent Access, 1 site** | 0.00436 | **$4.06** | $4.06/TB | **yes, Virginia** (tested); Oregon not tested |
| Active Archive, 3 sites | 0.00532 | $4.96 | $19.74/TB | no (Paris, Milan) |
| Cold Archive (tape, 4 sites) | 0.00197 | $1.84 | $9.89/TB, up to 48 h | no (Paris) |
| Backup Storage | 500 GB included with a dedicated server | – | FTP, NFS or CIFS | same account |

- The Canadian price book is a little lower: CA$0.00584/GiB, about US$3.76/TB for Infrequent Access, but our account is in the US one.
- **Durability:** data is erasure-coded across servers, but **inside one data centre**. OVH says
  losing that data centre can lose the data. Its terms make the customer responsible for keeping
  copies "geographically distant and outside the Services". Virginia is far enough away, but still inside OVH's services, so it meets only the first half.
- **Account closure:** content is deleted irreversibly when a service ends. A suspension alone
  doesn't delete it. Suspension can be immediate for illegal content or a third-party complaint,
  which is the main risk of storing customers' files in the account that runs production.
- **Reselling:** allowed by OVH's international terms; OVH US's own terms still have to be read. The terms cover using the service on behalf of third parties, provided we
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
  project id or database name in them. No name is used twice, except the control store's, which must be findable: each of its copies is a new version.
- `MirroredBlobStore` writes to a list of providers: **one today**, more later. A copy counts as sent only when
  every one of them has it, and each failing side is retried and reported separately. It isn't needed until the second provider.

Below, "every copy" means every provider configured at the time. The backup buckets are separate from the customer tier's.

#### What is backed up

Joe, 2026-12-17: **not every tenant by default.** What we run as a service, and what it takes to rebuild the server, is always backed up.
Anything else a tenant keeps is backed up only if the tenant opts in, and that is billed. After a disaster, a tenant that didn't opt in redeploys,
which it can, because the control store (its projects, domains, secrets and settings) comes back.

- **Always:** managed databases, managed mail, a project's ordinary files in our **local** S3-compatible object store (which is billed already), and the control store.
- **Opt-in, billed:** everything else. Today that is server apps' data disks.
- **Never:** what a deploy rebuilds (site files served from the edge, build layers), and any future remote (cloud) storage tier, which is already off the server.
- **Opted in from the start:** a few projects the owner has chosen, once disk backups land ([step 4](#order-of-work)).

Each thing we back up is an **item** with its own random id. One backup of it is a **copy**: a list of remote files.

| Item | Backed up | One copy is | Made |
|---|---|---|---|
| A managed database | always | one file (today's tars, which sit on the same disks as the databases) | nightly |
| A project's mail | always | a copy of its whole disk ([managed-mailboxes design](managed-mailboxes-design.md#7-backups-and-restore)) | nightly |
| **A project's ordinary files** | always (local object store only) | its object index, plus the segments on our own disk that it names | nightly, and the index hourly when changed |
| **The control store** | always | one file, with the wrapped keys and the catalogue of backups, under a fixed, findable name | nightly, and hourly when changed |
| A tenant data disk | opt-in, billed | one file, the whole disk at one moment ([design](disk-backups-design.md)) | nightly |

- **Segments and message bodies never change once written, so each is sent once**, soon after it arrives. Later copies just
  name it again. An unchanged item gets a new copy that names the same files, with nothing uploaded.
- **The index copy names only what is already in Virginia.** For each file that is the newest version that has arrived
  there, which may be older than the live one. Files with no version there yet are listed apart, as not backed up. The index
  therefore has to remember, per file, which version was last sent. Without an index no segment can be matched to a file.
- **Order in each round:** files first, then a small **copy record** listing them, then the control store last. A copy without a record doesn't exist.
  Before writing a record, the host checks the bucket's listing and sends again anything missing.

#### The life of a copy

Two programs share the work, each with its own OVH key. **The server** (jkbase itself) can only add and read. **The keeper** is a small
separate program that runs once a day. Only it can extend locks and delete, and it alone decides what goes.

**For now the keeper runs on the production machine** (Joe, 2026-12-17: there is no other suitable one). It has its own system user, service and
key file, and the server never loads that key. So an ordinary bug in the server can't delete backups. **A break-in can**, once the locks
run out: jkbase-server itself runs as root, so anyone running code in it can read every file on the machine, the keeper's key included. The locks are then the only protection: about 30 days to notice. The keeper
uses nothing else on the machine, so it can move to another one later by moving its key and notes. Running it: [keeper.md](keeper.md).
Stopping a first round that harms the platform: [backup-watch.md](backup-watch.md).

1. **Sent.** The bucket locks every new file for 30 days in **Compliance mode**: nobody can shorten that, not even
   the account's own credentials. (Governance mode can be bypassed.) The server isn't allowed to choose lock dates.
2. **Good.** The keeper downloads the copy, decrypts it and opens it: a database must open, a disk must pass a file-system check, an index or
   mail tree must parse and everything it names must be there. Until then a copy is "unchecked", and nothing relies on it.
   Tenants wrote these bytes, so they are only opened inside a throwaway microVM ([below](#how-a-copy-is-opened)). Checks run one at a time, at the lowest disk and CPU priority, so
   customers' sites don't slow down.
3. **Kept.** A copy is kept for 30 days after its upload. **The newest good copy of each item is kept however old it is**, or the
   newest copy if none has ever passed (then also the newest not found bad, and every copy no check could judge: any may be the only one that restores). So backups that fail, stop or turn out bad never push out the last good one. (Today's
   `prune_db_backups` also ignores age, but it counts backups nobody has checked.) Each day the keeper
   extends the lock on the record and every file a kept copy names, to the day that copy may go. For the newest good copy that is always 30 days ahead.
4. **Retired.** When a project, database or disk is deleted, the host writes a **retire note** for the item, unless no copy of it was ever started. Missing copies never
   mean "deleted"; only a note does. Extension stops at once, and 30 days later every copy goes, the last good one included.
5. **Gone.** The keeper deletes a file when its lock has run out and no copy still in the bucket names it, so a copy goes before its files. It deletes each version by its id. Because a
   segment lives exactly as long as the copies that name it, an old index can always be restored with its files.

A deleted file or mailbox needs no note: the next good copy no longer names it, and the older ones are gone 30 days later.

**Hourly copies** of indexes and the control store go to a second bucket, in OVH Standard (no minimum), with a 2-day lock. The keeper deletes
them after that, so there are at most about 72 of each, not 720. The nightly ones are in Infrequent Access and follow the rules above.
The hourly bucket is the optional `[hourly]` section of the server's backup config (`bucket`, `credentials_file`, and `endpoint` and `region` defaulting
to the nightly bucket's); without it there are no hourly copies. It must be another bucket with its own key.
Each key's policy is the server key's (see [Trial results](#trial-results)), for its own bucket only. An hourly copy puts its record, its index and
one small part list of its own there. Its list holds only the parts sent since the last nightly copy listed them; for the rest it names the nightly part
lists as they are, in the nightly bucket, where every part lives too. A nightly list is locked 30 days, so it outlives the 2-day hourly copies that name
it, just as the parts do. Nightly part lists are sent once and named again by later copies until under half of their entries are live; an hourly copy's
own list is written fresh each time and never named again.

**The server checks before it names.** Before a record names a file, the server lists the bucket and finds that file's exact version at its sealed size;
listing reads about a thousand files a request, where asking file by file would cost a request each. A nightly copy checks everything it names: every
part, every part list, its index. An hourly copy checks only what is new: its own list's parts, its list and its index; the rest were checked by the
nightly copy that listed them. An answer that isn't a whole listing fails the copy and says nothing about any file. A part a listing leaves out is asked for
by itself before it counts as lost, at most 10,000 of them a copy. A part the bucket doesn't hold fails the copy, which then writes no record. The server forgets that it sent the part
and sends it again under a new random name, and the next copy names that one. A copy that failed this way got something done, so the next
is tried 10 minutes later each time. Any other failure doubles the wait, up to 6 hours.

**After losing the whole server:** `docs/restore-control.md` puts the control store back with only the recovery key.
Then `restore-disk` puts back the apps' disks that were backed up, and after it `restore-db` brings the other managed databases' copies back as local
backups, which their owners restore.

**Restoring one project's index and files by hand:** `docs/restore-files.md`. A copy that lacks a part is refused, unless the operator says to go on
without the objects it held; a slow-tier copy that is gone is only reported, because the backup never held it. With the project's data key each
part's own key derives from its id, so the part lists are read only for a project that was deleted, whose data key went with it.

<a id="read-limit"></a>**The job reads this server's disk no faster than a set rate:** `read_limit_mb_per_s` in the backup config, 5 MB/s unless it says otherwise (1 to 1000; 0 is refused, and there is no "none").
Tenants' VMs snapshot to the same disks, and an idle priority alone doesn't keep a steady read out of their way: a hard disk is busy with what it was already given.
Mq-deadline can leave an idle request waiting for 10 seconds, so what others may have to wait for runs at normal priority, whoever does it (`jkbase_pace::priority`):

- Every commit to the control store or an object index, and opening or closing an index: they hold that store's one writer lock.
- Reading a live control store or index: a commit that writes a page waits for whoever is reading it. The I/O class only; the CPU priority stays low.
- Making, writing and removing the job's own scratch files: others' commits can wait for any write or journal entry on the same file system. These files are never synced, as a crash throws them away,
  and a large one goes to the disk 4 MiB at a time (`jkbase_pace::scratch`).

Reading files nobody writes stays at the lowest: database copies, object files, scratch files. One thing can still wait for that: a customer's read of the very part of an object file the job is reading at that moment.

- **One limit for all of it**, in the first round and every later one: databases, object files, indexes, the control store, part lists, every hash and check, and each time a file is read again to upload
  it or to retry. A read counts whether or not memory answered it. So a file counts about three times (read to seal it, the sealed file hashed, then uploaded): a GB that doesn't compress takes 10 minutes at 5 MB/s.
- **Small files are sent in groups,** up to 16 files and 8 MB together, oldest first; a larger file, or one in several parts, goes alone. However small a file is, sending it alone takes four commits, two in the
  project's index and two in the control store, each flushed to disk, and together they write some 26 pages. A group takes the same four between them, and two or three pages more for each further file whose name follows the last one's, more as the index grows, and about two or three times that for scattered or long names. A file that replaces one
  sent before takes two more, or two more for all of those in a group. In a group every file still has its own name, its own upload and its own check, one after the other; what they share is the booking, the journal's commit before the first upload, and the commit that
  records them and names each version by what its own key is by then. If they don't fit under the limit together, they go one by one.
- <a id="file-charge"></a>**Those commits count against the limit too:** 4 MB for a file sent alone, `file_charge_mb` in the backup config (0 to 100; 0 turns it off, for stores on an SSD), and for a group that much for the first file and an
  eighth of it for each other. A hard disk, or a mirrored pair, does 100 to 150 such writes a second for everyone together, and the bytes of small files would hardly slow the job down. At 4 MB and 5 MB/s at most 1.25 files a
  second go alone, or 7 in groups: some 30 to 40 writes a second either way, a quarter to a third of what such a disk can do (half or more, if the names are scattered). Raising the read limit raises that too.
  It is counted once the version or the group is recorded as sent, and waited for before the next: nothing is locked, booked or being uploaded meanwhile, and a project's delete ends the wait. A version that failed
  counts too, one found deleted or overwritten before anything of it was sent doesn't, if it was to go alone. 10,000 small files take 24 minutes for that, besides their bytes and uploads.
- **An upload in doubt is asked for, never assumed.** A crash, or a failure whose answer was lost, leaves uploads that may or may not have arrived: up to a group's. The next pass asks the provider for each by its name (it reads no
  listing). Not there: it may still land, so it is counted as locked until the provider has none of it an hour later either; then it no longer counts, and the file is sent again. There, and byte for byte what the file seals to: it is recorded. There, but anything else: it is counted as locked, and the file is sent again. No clear answer (an error, no reply in time, a
  download cut short): nothing is recorded, it is counted as locked, and asked for again in the next pass; after a day of that it is given up and the file sent again. A pass asks for at most 64 files, 32 MB and a minute, and no more after three such answers in a row.
  Only the file in doubt waits: the project's others, and other projects, go on. But after three unclear answers in a row the provider is taken for down, and nothing new of that project is sent: an outage costs a project three failed uploads, and three more each day it lasts. What can be counted twice that way, until its lock would end, is one group or one file sent alone per crash, and the uploads the provider wouldn't tell of for a day.
- **Writes aren't counted apart** otherwise. What the job writes to its work directory it makes from what it reads, at the same pace, and it is counted twice when read back, though that mostly comes from memory.
- **Two things run at full speed, and are waited for before or after:** the engine's snapshot of an index, and the control store's. Each holds a read transaction, and while one is open the tenant's (or the
  server's) writes make that store grow. The index is read ahead under the limit, so its snapshot mostly reads memory; one too large to read ahead is read at full speed. Both write their copy without waiting for the limit, but no more than 4 MiB of it at a time.
- **Three things go on side by side**, each with an equal share of the limit while they read: databases, object files, and the index copies with the control store. So hourly copies don't wait for a
  database of 20 GB, which takes 3.3 hours alone and up to 10 beside the others, nor for the first round of files. An hour's index copies stay within the hour while the changed indexes and the
  control store come to about half a GB.
- **The smallest database goes first, but none waits for ever.** One that has waited 12 hours, counted from when its project first had a copy waiting, goes before all smaller ones, the longest wait first. A newer copy
  takes the older one's place in the queue and keeps its wait; one sent ends it. A copy already on its way isn't stopped for another. If there is more to send than the limit allows, every database's copies come late, in turn, and none is left out.
- **Room in the work directory** is needed for all three at once: the largest database and the largest object (or part of one), each sealed, then up to five index copies with their sorted part lists, and one sealed index.
  Nothing checks for that room beforehand: a send that runs out of it fails and is tried again later.
- **An object file being read is kept** until it was, even if deleted meanwhile, so its space is freed later: for a GB, up to 10 minutes.
- **Not under it:** restores, tenants' own requests, and the check of local database backups, which runs with or without off-host backups and has its own rate, 8 MiB/s.

**No tenant's copies hold up another's.** One worker makes every index copy, one at a time, so its time and the half-done copies it keeps on disk are shared **by owner first** (the
tenant, or the project itself if it has none), then among that owner's projects:

- Turns go round the owners. A turn is 5 minutes, spent on as many of the owner's projects as fit. A round makes turns for up to 30 minutes, or until there is no work left.
- A copy that needs longer stops at a safe point and carries on at a later turn. At most four copies wait half done, **one per owner**. An owner who needs
  a place joins a queue, once, however many big projects it has, and its spot is for the first of them alone:
  when that project's copy ends, fails, is dropped or isn't due after all, or the project is deleted, the owner goes to the back. So nobody keeps a free place waiting for one project after another.
- While an owner has a place, or one is free for it, every other turn of its starts with that copy, and the turns between start with its other projects. So neither
  the big copy nor the small ones wait for all the others.
- Only a copy that outlasts a whole turn takes a place. One cut off because its owner's other projects used up the turn starts again, first of these in the next turn.
- A nightly copy not finished in a day (an hourly one, in 6 hours) is dropped, with its staged index, before the next turn, whoever's turn that is. Its place goes to
  the next in the queue, in the same round, and its owner queues again at the back. All that is left of it are the nightly part lists it had already sent and
  recorded, which the next copy names. The snapshot, the sort, the check of every part, the index's upload and the check at the end are all done again.
- One step of a copy can't be cut short: writing the staged index, sorting its parts, or uploading it. An upload cut off would only start again. These steps grow
  with the project's index, which its object quota limits (1,000,000 by default); [how long they take](#index-copy-times) is below. An owner whose turn takes
  two whole turns or more sits out the extra ones.

- Just before the snapshot the live index is read once from start to end, so that the snapshot's walk in key order finds it in memory: on a hard disk those random reads are nearly all
  of a copy's time. Only if the index is at most a quarter of `MemAvailable`, as the snapshot's own copy may take as much again and other tenants' files are cached in the same memory; without
  a lock, and under [the read limit](#read-limit), which is waited for here even if the index isn't read. If the turn ends first, a copy with a place to wait in reads on to the end; one without queues for a place, without a
  snapshot, which would only be dropped. This read isn't at idle disk priority (above), and that would be little protection from it: it lets others' queued requests go first, but not before those the disk already has, and
  [made no measurable difference for builds](build-io-priority-design.md).
- A project's first copy waits until a round of sending files has ended that began after the project was noted, an hour at most: made before, it would name nothing for a day.

<a id="index-copy-times"></a>Measured on a development machine with an NVMe disk, and no network between it and the provider's stand-in:

| Objects | Index | Whole copy | Longest steps | Listing requests |
|---|---|---|---|---|
| 100,000 | 270 to 540 MB | 8 s | | 1,603, 16 at a time |
| 1,000,000 | 4.3 GB | 7 to 8 min the first, 4 to 5.5 min a repeat | snapshot 150 to 240 s, sort 24 to 56 s | 16,021, 16 at a time |

**Not measured:** production's hard disks, which are likely slower, and the index's upload over the real network. **Measured without the read limit**, which at 5 MB/s sets the time of most steps: up to 6 GB
is counted for each GB of index, so 20 minutes, or an hour beside the other two. The 4.3 GB index then takes 1.5 to 4 hours, its longest step (reading it ahead) 15 to 45 minutes.

The worst delays, with `A` owners that have a copy due or under way (or so many projects that looking through them takes a turn), `G` of them with one that outlasts a turn, `L` the longest single step, and `P` the time from one round to the next:

| | Worst case |
|---|---|
| An owner's next turn, `R` | `ceil(A × (5 min + L) / 30 min) × P`, and `1 + floor(L / 5 min)` times that if its last ran over (for those behind it in the queue too) |
| A project whose copy fits in a turn | `R × (4 + 4 × own / 5 min)`, where `own` is the work its own owner has ahead of it, the big copy in its place aside. Half that if the owner has no big one |
| A bigger one, needing `t` of work: the wait to start in a place, once found to be bigger (the row above) | `2 × R + ceil(max(0, G − 4) / 4) × (24 h + P + R)`. An owner's several go one at a time, each waiting anew |
| ... and then the copy itself | `2 × ceil(t / 5 min) × R`, however many projects its owner has. It must end within 24 h, so `t` up to about `5 min × 24 h / (2 × R)` can finish |

With the 4 minutes for `L` measured without the read limit, one turn in the worst case is 9 minutes, so three owners fit in a round. A million-object copy needs 8 minutes, the network aside.
At a 50-minute `P` it is then sure to finish while at most 23 owners have copies to make. **Under the read limit both are many times longer** for an index that large
(above), and far fewer owners fit: next to others' copies its nightly one may be dropped after its day, and begun again. Indexes of up to about 100 MB still fit in a turn, or two.

So another tenant's number of projects doesn't matter, and up to four owners with big copies wait only for their own turn. **Two things in these bounds have no cap:**

- **Accounts.** Registration is open, so one person with many accounts counts as many owners. With 17 accounts, each keeping a copy going for a whole day, they could
  make another tenant's big project wait up to about five and a half days for a place (from the table, at `L` of 4 minutes, so longer under the read limit). A place is then no use without enough turns in its 24 hours:
  with enough accounts keeping the turns full, **a very large project's copy may never finish**, only be dropped and started again. Simulated at 85-minute rounds,
  that takes about 60 owners for a copy of 15 minutes' work, 20 for one of 30 minutes, and 9 for one of an hour. Nor is the number of projects per account capped, but that only slows their own owner.
- **The rest of the round**, which is part of `P`. Copies take up to about 35 minutes and the pause between rounds up to 15, so `P` is
  about 50 minutes plus the retire notes and the control store. Databases and object files go beside the copies, and lengthen them only by their share of the read limit.
  The notes all go, one small upload for each deleted project, or dropped database, that a copy was ever started for. One deleted before that needs none, so making
  and deleting empty projects adds nothing.

**Sending files is shared by owner too**, in the same way, as a copy names only files already sent. An owner's turn is 5 minutes, 4 GB or 1,000 versions, whichever is used up
first, and its projects share it. A version already uploading when the turn ends is finished, and an owner whose turn takes two whole turns or more sits out the extra ones. A project
cut short because its owner's others had used part of the turn goes first in the next, with a whole one. A round goes round the owners until nobody has files left that can go, or 30 minutes are up.
Turns sat out count only while others take theirs, and are forgiven only when a round ends with nobody left waiting.
A turn cut off having got nowhere, because its uploads fail (a stalled provider can hold one for 10 minutes), isn't repeated in the same round: it would make up most of it.
If it had only what its owner's others left of a turn, that project starts its owner's turn in the next round, with a whole one: otherwise one file that can never be sent, being the
oldest, could keep the project's others from ever being tried. A round in which uploads failed forgives no turns sat out, as files a turn is due are left.

**A file this server can't read stops no other.** A file whose bytes are lost, cut short or unreadable on our own disk is marked so in the project's index and passed over, and the files behind it
are sent. It keeps its place in the queue and is tried again an hour later at the earliest, at most 64 failed tries a pass, those longest untried first; replacing the file ends the mark.
A marked file is first read whole from our disk, before any of the limit is booked for it. If that goes well it is a file like any other again, at its old place: if it doesn't fit the limit it is
said to wait for that, and those behind it wait too. If not, it stays marked and holds up nothing, at the limit or below it. One read may outlast its turn, as an upload may; after reads that failed,
the pass still tries one more file.
Marks outlast restarts. Any other failure is taken for the provider's: three in a row end the project's pass, however many unreadable files lie between, and those cost the provider no request.

**A copy counts only if it is what was stored.** Bytes can change on our disk without changing in number, so the MD5 of the very bytes sealed is taken as they are sealed, and compared
with the file's etag before the version is named. The upload waits for the whole segment to be sealed, so a file of one segment that has changed is never uploaded.
A multipart file's etag is a hash of its parts' MD5s, and its segments are its parts. Each part's MD5 is kept in the index with the record of its upload, so a send taken up after a restart is
judged by what was read before it, with nothing read twice. It costs 1.25 s of one core per GiB beside the 1.1 s of sealing (4 GiB from memory, on the
dev box's Ryzen 9). Which part is wrong isn't known, only that one is, and only once the last has been read: those before it are uploaded by then.
They stay, counted against the limit, named by no copy and so found by no restore. A later try that reads the same uploads none of them again. On a disk that answers now wrong, now right,
a try can send again the parts that were read wrong before, each locked for 30 days: at most one try an hour, and only the owner's limit bounds the total.
If such a file stays wrong for over 30 days, the keeper may delete the parts sent for it, as no copy names them. Once it reads right again and is named, the next nightly copy finds them
missing, writes no record, and the parts are sent again before the copy after it.
- A file that has changed is marked like an unreadable one, with its own reason, and is tried on the same schedule. The version sent before it stays the backup. Each try reads the whole file,
  uploaded parts included; once it reads as it was stored, only parts that were uploaded wrong are let go of and sent again.
- **Some files can't be checked**: a multipart file taken over from index layout 1, whose parts became one segment; one whose upload was cut off by the upgrade to this version; and any
  etag that isn't an MD5. They are sent, recorded as unchecked, and counted in the log. Versions sent before this version count as unchecked too. None is ever said to be checked.
- Slow-class files are the mover's, which doesn't make this check. An empty one, sent as any other file is, gets it.
- **A database's** tar is hashed as the database gives it, and compared while it is sealed: one that changed on our disk since is not uploaded, and the last good copy stays. That covers
  the tar alone: what the database held when it was read is its own engine's to check.
- **The control store and the indexes** are copied afresh, row by row, straight from the live store. Nothing compares those rows with what was written: redb has a checksum for each page, but checks
  it only when repairing, or when asked with the store closed to everyone else. A row that no longer parses, or an index whose counts don't add up, fails the copy; a changed byte inside a value may not.

With `A` owners that have files to send, and `L` the longest a turn runs over:

| | Worst case |
|---|---|
| An owner's next turn, `R` | `ceil(A × (5 min + L) / 30 min) × P`, and `1 + floor(L / 5 min)` times that if its last ran over |
| A project's next pass | `R × (1 + 2 × own)`, where `own` is how many turns' worth its owner's other projects have to send, one each at most |

Another tenant's number of projects doesn't appear here either, but the number of accounts does. `L` is mostly the upload of one object, after a failed read of another at worst, so only its owner's storage quota limits it.
We haven't measured it.

**No project goes without a nightly copy in silence.** The server logs an error, about once a day for each project, when one with an object store has had no nightly copy finished for
two days, or none within two days of its first falling due. Both times are in the catalogue, so restarts don't reset them.
A time more than 10 minutes in the future, from a clock that was ahead and then set right, is ignored: it puts off neither the report nor the next copy, and doesn't count against the
copies allowed a day. So one such correction allows at most one more day's copies. `late_copies` returns the same list for a later alert or the console.
A nightly copy dropped for not finishing within a day of its snapshot is counted in the catalogue until one is finished: the error and `jkbase backup` then say how many didn't, and how many files
the project had. The count doesn't say why: the project may be too large, or the provider or the server too slow. Copies lost to a server restart, or dropped for want of a place to wait in, are
not counted; the project is still reported once late.

**Nor do files wait in silence.** A nightly copy finishes without the files still queued, so it isn't late however long they wait. The project's index therefore keeps, for each file,
since when it has held something that is not backed up. Overwriting it doesn't start that anew, so a file that changes too often ever to be sent looks as old as it is. It ends when
the version that is live has been sent, or the file is deleted. If an older version arrives while a newer one is live, the wait counts from when the newer one was written.
About once a day the server logs an error for each project with files that have waited two days or more: how many, how large and since when, never a name. A project's files count from when its
first copy fell due at the earliest, so turning backups on doesn't report everything already there, and a time still to come counts as too long.
It looks at the first 100,000 queued files of a project. If none of those has waited too long but there are more, the error says that they couldn't all be checked.
Files this server can't read, and those that aren't as they were stored, each get an error of their own, also about daily and with only their number, from the first day: waiting won't
send them, and the disk may be failing.

That time is **index layout 5**. A layout-4 index is upgraded when first opened: what is already queued then counts from that moment, as nothing says how long it had waited, and so do
slow-class files still on our disk. An older server
refuses a layout-5 index, so going back needs the index as it was. **Index layout 6** adds the marks of unreadable files and their number. A layout-5 index has none, so it is only
stamped when first opened, and a server that writes layout 5 refuses it from then on. Copies of layouts 4, 5 and 6 can all be restored, and the keeper must accept all three.

A restart forgets the turns, the places and the queue: half-done copies start again, and the bounds count from the restart.

At start-up the server checks that each bucket locks in Compliance mode, 30 days nightly and 2 days hourly, and sends a bucket nothing until it does.
A wrong nightly lock stops everything, and database copies wait for the first round that may send them. A wrong hourly lock stops only the hourly copies.

**How often things are checked.** Indexes and the control store: every nightly copy. Segments and message bodies: once on arrival, then once a year.
Databases, disks and mail trees: the first copy, then one a week, because each check reads the whole copy back. If one fails, the keeper alerts and tries
the newest copy again the next day. If a check comes to nothing, a second copy of the item, the one that has waited longest, is tried the same day. So the newest good copy of a healthy item is at most about a week old. Weekly checks cost about $0.59 a month per TB of nightly copies kept.
The keeper alerts when an item has no new copy for two days, or no good one for ten.
**A check isn't a restore:** mail's go-live still needs one full restore done by hand, using only the recovery key, and we repeat that twice a year.

#### Setting up a backup bucket

By hand, with the bucket owner's key, before a server is given the bucket:

- **Its storage class and its lock**: Infrequent Access and 30 days for the nightly bucket, Standard and 2 days for the hourly one, in Compliance mode.
- **A lifecycle rule that aborts unfinished uploads 7 days after they began**, for the whole bucket, and does nothing else: no expiry, of versions or of delete markers. In S3's terms `AbortIncompleteMultipartUpload` with
  `DaysAfterInitiation` 7. It touches unfinished uploads only, never a stored file.
  - A file over 1 GiB goes up in parts. If the server stops, crashes or gives the upload up halfway, the parts sent stay and are billed, in no listing of files or versions, so neither the server nor the keeper sees them.
  - The server's key [may not abort an upload](#trial-results), and doesn't get that right: this rule is what ends them. Nor may it read the rule, so **the server can't check it**: read it back with the owner's key after setting it.
  - Seven days is longer than any upload takes. Try the rule on a trial bucket first: that OVH acts on it isn't shown under [Trial results](#trial-results).
- **The keys**, each with its own policy ([Trial results](#trial-results)).

#### How a copy is opened

Each copy gets a Firecracker microVM of its own (`crates/jkbase-copycheck`), which ends with the check. The VM has no network. It sees the decrypted copy
and the list of its parts, both read-only (but for an app's disk, whose journal has to be replayed: the drive is the keeper's own scratch copy), an empty scratch disk, and a 4 KiB drive for its answer: good, bad or "could not tell", and why.

**systemd is the jailer.** The keeper connects to a socket only it can open; systemd starts one instance of `jkbase-keeper-check@.service` for it, as a user
that exists only that long, with `/dev/kvm`, no capability, no network, and an empty root directory into which only the VM's own files are mounted. The keeper passes the
drives as open descriptors. No code of ours runs as root. Two other ways were turned down: putting the keeper in the `kvm` group, because whoever broke out of the VM
would then be the user that holds the keys that open and delete backups; and a root helper with Firecracker's own jailer, because that is root code handling tenants' files.

**The answer is the tenant's word.** A copy that takes over its VM can call itself good, and no more: the answer is a fixed block, read by hand, and counts only
for the copy that VM was given. Anything that isn't exactly an answer, and a VM that hangs, dies, runs out of memory or never starts, is "could not tell".
So is the engine being killed at any point, and any table, field or format this version doesn't know. None of that is ever recorded as good or bad:
a person is told every day until a check comes to an end. Until the item has a good copy such copies are all kept, however old, and only a person can give one up (docs/keeper.md).

**A control-store copy may hold tables its own server doesn't know,** after going back to an older one. They are copied whole and the copy is marked, if they are
of one of the two kinds all our tables have; with any other the copy fails. Only a server that knows every table restores it. What that means for the checks: [keeper.md](keeper.md#after-going-back-to-an-older-server).

| Kind | Good means |
|---|---|
| Files index, layouts 4 to 6 | The database passes its integrity check (a checksum on every page), every rule a restore holds it to is kept, and the index and the part lists say the same of every part: file, version, sizes, checksums and encoding, compared as a restore compares them. |
| Control store | The same integrity check, every table is one we know and every row is read, projects, keys, secrets, domains and the like parse, the store opens, and it moves to a new host by the restore's own code, all but opening the data keys. |
| Managed database | The engine this host would restore it with restores it, exports all of it, and still has the whole log and the last version the backup lists. |
| An app's disk | Its journal replays whole, `e2fsck` then finds nothing to repair, and the kernel mounts it read-only and lists its root ([design](disk-backups-design.md#the-keepers-check)). What its files hold isn't looked at. |
| Mail | Not in backups yet, so the keeper has no check for it. |

The control store and the indexes are written by the server, but go through the VM too. They are full of names tenants chose, and anyone who can upload
to the bucket can make one up.

**What a check can't see:** the engine's tables carry no checksums, so a value that was already wrong when the backup was made reads as a value. Damage after that
is caught, for every kind, by the SHA-256 of each file before it is opened.

#### What the keeper trusts

- **From OVH:** random names, version ids, sizes, upload times and lock dates.
- **From the server, encrypted to the keeper's own key and to the recovery key,** so they can still be read if the machine is lost: copy records and retire notes. A record holds the item's random id, a
  hash of its owner's random id (so that checks can go round owners, and not round what each has), its kind, and each file's name, version id, size, checksum and the key for that one file. No project, database or customer names.
  An index record also names part lists, sealed like any other file, whose keys are in the record, so the recovery key alone opens them. An hourly record's
  lists are its own, in the hourly bucket, and the nightly ones, in the nightly bucket. The keeper expands every list as if the record named its parts.
- **Its own notes:** what passed, and when. If it loses them, it deletes nothing until every item has been checked again.
- **Nothing, when in doubt.** It also deletes nothing if any part of a listing is missing, if a record can't be opened (until a person gives that one up in its config),
  if a copy's part list can't be read (one that is damaged, so that nobody could restore the copy, for 7 days and at least 5 looks; one the keeper doesn't understand, until it is updated or a person gives the copy up),
  if a copy that was good has lost files, if a copy is gone whose lock still runs, or if its clock and OVH's differ by over 10 minutes. With the clock in doubt it extends nothing either.

**If the server has a bug,** or someone breaks into a part of it that isn't root, such as the mail service, it can add bad copies and false notes but can't delete anything:

- Bad newer copies fail the check, so the good one stays. A second version under a used name replaces nothing, because records name exact versions.
  A restore can always pick an older control-store version by its upload date. The control store can't be retired.
- A mistake must last 30 days to have any effect. If a later good copy names a file again, it stays. If copies still arrive for a retired item,
  the note is ignored and we are alerted.
- **Large deletions go through without asking, but send an email.** Joe chose not to approve them (2026-12-17). Each day the keeper adds up what is newly due to
  go. Over 10% of the items or bytes in the newest good copies, or more than double the usual growth (a month's mean, at least 1% of what is kept, once there is a week of it), sends one email that day, up to 30 days before anything is deleted.
- **Nothing goes untold:** a signed report naming what is about to go is on disk before the first deletion, whatever fails afterwards ([keeper.md](keeper.md)).
- One switch stops all deletion while we investigate. Locks keep being extended.

**If someone breaks into jkbase-server, or gets root any other way,** they can stop new backups, send false emails, read the backups, and delete each file when its lock runs out.
What was locked before the break-in stays until then, and the newest good copy of each item has about 30 days. To recover, we revoke both keys from
outside the server, make new OVH and decryption keys for a new keeper, extend the locks and restore. So:

- **The OVH account's own API key and login are never on the server.**
- **Something outside the server must notice.** A small daily job on GitHub Actions, in a private repository, emails Joe if any of these is true:
  no new copy has arrived for two days; a file's lock ran out over three days ago and the file is still there, which means the keeper has stopped or isn't deleting; the total stored
  fell by more than 10% since the day before; or a lock runs more than 40 days ahead (below). Listings carry no lock dates, so it reads each file's retention,
  one request per file: at about 500 a second, a million files take about half an hour a day. Its key can list files and read lock dates, but not read contents or delete. It also covers a dead server, which can't send its own alert.
  **It can be fooled:** someone with root who keeps sending junk copies, keeps some locks extended and deletes slowly can still go unnoticed.
- **The keeper's key can also lock files for longer, perhaps for years,** and nobody can undo that, so an intruder could leave us paying for what is stored.
  **OVH can't cap lock length** (tested 2026-12-17: it rejects every lock condition in a policy), so the outside check alerts on any lock
  that runs more than 40 days ahead.

**What is left:** an intruder in jkbase-server, or with root, who stays unnoticed for over 30 days can erase every backup. Moving the keeper to its own machine is the fix,
and should happen before strangers' files depend on this, or sooner if a second server is rented.

The keeper reports to the server what passed and what went, so the catalogue stays true, and the server alerts if no report comes for three days
([keeper.md](keeper.md), "What the server does with a report").
If the keeper stops, nothing is deleted, even after locks run out, because OVH deletes nothing by itself. The same is true if the whole machine is lost.

#### A limit on files that keep changing

A tenant who overwrites files all day would fill Virginia with locked versions. Each tenant may therefore have at most **twice its storage quota**
in Virginia in ordinary files and message bodies, counting everything not yet deleted there, and at most twice its object-count quota in files,
so endless tiny overwrites are limited too. That is room for all its data plus a full turnover every month.
At a 100 GB quota the worst case is 200 GB: $0.81 a month to keep, and at most that again to check.

- Files are sent oldest change first, and only the version that is current when its turn comes. Ten overwrites in a minute are usually one upload.
- **At the limit, uploads to us still work, but new versions wait to be sent.** The last version that reached Virginia stays, and keeps
  its lock, until a newer one arrives. Waiting files go as older versions expire, within 30 days. Mail can't leave messages out, so its whole copy
  waits and the last good one stays.
- **Nobody finds out too late.** `jkbase backup` shows the project's owner the last good copies, how much of the limit is used, and how many files wait, since when and why
  (queued, limit reached, key pending, sending failing, unreadable on our disk or not as stored), and how many are unreadable whatever holds up the rest; `--files` lists them. The limit is shown to the owner alone, as it tells of all their projects. The console is to show the same.
  - **A file sent is not yet backed up:** a restore brings back only what an index copy names. So "all backed up" is said only when nothing waits and the last good copy holds every change
    since (the index counts changes, and keeps the count its last copy was taken at). Otherwise it says there is no good copy, or from when a restore would bring the files back.
  - **What the project has is listed, copied yet or not:** its object store and its database. Mailboxes and data disks are named as not covered until they are.
  - **"Limit reached" goes by use now, not by the alert's level,** which lags. It is why files wait only while the next one doesn't fit, which for a big file can be well before 100%.
  - **Slow-tier files** are off this server but in one place only, and those still to be moved there are in no backup. Both are said.
- **We get an alert at 80% and at the limit,** an error in the server's log, once each time an owner crosses one. A level is only left 5 points below where it was entered, so use that
  hovers there says nothing twice. A crash can repeat an alert but not lose one.
  The level follows what is used apart from the send in hand: before it books its room, and after it gives it back. So room that came free and was filled again between two sends is alerted
  again, and a send that keeps failing at the limit isn't alerted at all.
- **The tenant is to get an email too, but nothing can send it yet.** It needs a sender for the platform's own mail, apart from any project's, verified account addresses (today's are
  taken as typed), and managed mail switched on. Until then the notices wait in the control store, joined into at most one for each owner that says from where to where its level went.

Databases, mail trees and disks are limited another way: one copy a night, plus one on demand per tenant per day. Deleting and recreating them doesn't reset that.
The nightly copies alone come to about 31 full copies: a 100 GB database costs up to about $13 a month to keep, plus weekly checks and any on-demand copies, which database and disk prices must cover.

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
- The slow tier's own copies are not backups: the mover can delete them, and they aren't locked. An ordinary file that moves to slow leaves
  the backups like a deleted one, over 30 days.
- Reads go to Virginia, and, once a second copy is configured, to it if that fails. Every byte passes through our server, so its network
  link and disks are shared with everything else. The mover reads at idle disk priority for the first hour of a move, then at normal, so that a large object gets there on a disk that is never idle.
- Any other S3 provider is a config change. **Replacing** one is a re-copy from the other: about
  $4/TB to read it out of OVH.

### What the sync app adds

A bounded cache of recent segments on our disk, kept as ciphertext. Nothing else in the tier changes.
The app would split files into pieces of about 4 MB and deduplicate only **within one project**, never
across projects, because that would let one tenant test whether another holds a file.

### Turning it on

The remote side is off unless `--slow-tier-config` (env `JKBASE_SLOW_TIER_CONFIG`) names a TOML
file owned by the server's user and not writable by others:

```toml
work_dir = "/var/lib/jkbase/slow-work"     # private temp files of sealed segments

[[target]]                                 # one per copy; one today (Virginia)
name = "ovh-use"
endpoint = "https://s3.us-east-va.io.cloud.ovh.us"
region = "us-east-va"
bucket = "jkbase-slow"
credentials_file = "/etc/jkbase/slow-s3.env"   # 0600: AWS_ACCESS_KEY_ID= / AWS_SECRET_ACCESS_KEY=
```

A fault in it stops the boot; an endpoint on our own `storage.` host is refused. Unset, nothing
moves, no remote reader exists, and STANDARD_IA uploads stay on local disk. Sealing and reading
need the backup keys, so the tier also needs `--backup-config`: without it the passes that need
keys don't start, and that is logged once. Draining and the provider check run either way. A boot
missing either config while objects were already moved is not refused, but those objects answer
500 until both are back (their copies are intact); the boot logs at `error` how many there are.
So the watcher that can switch the backups off ([backup-watch.md](backup-watch.md)) can't be armed with the tier on.

The passes (`slow_remote::runner`), each holding the project's write gate per step and stopping
at shutdown or when a delete drains the project:

| Pass | Every | What it does |
|---|---|---|
| Mover | 60 s after the last round | one bounded pass per project (1,000 objects, 8 GiB, 10 min) |
| Release | 15 min | frees segments a confirmed index backup names, after every copy reads back; a check the provider keeps failing backs off (15 min doubling to a day) and is given up after 8 |
| Drainer | 10 min | deletes remote garbage, then the control store's delete queue |
| Provider check | 1 h after boot, then daily | compares every copy's listing with every index; skipped while `.index-restore` exists |

Read metering: the gate charges a slow GET's length before the status line; a moved object's
reads then add what the provider sent beyond the plaintext delivered (whole sealed chunks), so a
completed read is charged exactly the bytes fetched. A remote read longer than what is left of
the month's cap is refused before anything is fetched. The operator sees the host's counters at
`GET /slow-tier/stats` (admin token; 404 otherwise), with each pass's `loops` status (running,
and restarts: a pass that panics or returns on its own is logged at `error` and restarted after a
backoff), and each project's usage shows its bytes awaiting release.

## What customers see

- **A "slow" class per object**, next to the default. It is set on upload with the standard S3 header
  `x-amz-storage-class: STANDARD_IA`, so existing S3 tools work. A bucket can also default to slow, or
  move objects there after N days. Both are in the console and CLI.
- **How slow:** usually a fraction of a second longer to the first byte, then normal speed. No "restore
  request" and no waiting hours. In the trial small reads usually started in 0.1 to 0.2 seconds, with one at 0.6. It isn't a promise.
- **Moving back** is a button or a copy onto itself. The S3 copy operation doesn't exist in our store
  yet, so it has to be added.
- **Price, decided 2026-12-18: $12 per TB-month**, reads $10 per TB, TB (10^12 bytes), the 30-day minimum per object
  passed through. It lives in one constant, `jkbase_common::slow_tier::PRICING`; customers see it, their figures and the
  month's estimate at `GET /projects/{id}/slow-tier`, in `jkbase slow-tier` and on the console's Storage tab. One OVH copy costs about $4.06/TB plus $4.06/TB read; two would cost about $8.12/TB. R2's equivalent is $10/TB plus $10/TB read, and
  B2 is $6.95/TB, so we'd be selling convenience, not the lowest price.
- **What we promise:** encrypted, and the number of copies we really keep: one, in Virginia (2026-12-18). We
  don't advertise two until there are two. Once an object's local copy is freed, losing the provider copy loses the object. **What we must say plainly:** deleting
  is final, and this is not a backup of itself.

## Encryption and keys

- Every project gets its own random 256-bit data key. Each segment or backup gets a key derived from it and the segment's
  random id. Data is sealed in fixed-size chunks (64 KiB), so a ranged read fetches only the chunks it needs.
- The segment id, chunk number and "last chunk" mark are authenticated. A provider can't swap, reorder
  or cut short data without the read failing. A failed check is an error and tries the other copy, never returns bad bytes.
- Each project key is stored in the control store **wrapped twice**: by a host key in a separate root-only file, for daily
  use, and to a **recovery key** whose private half is never on the server. Joe keeps that half in an end-to-end encrypted store with a copy on his own computer, so it
  survives losing the server. The server holding the synced copy can't read it. **That store syncs through this same server**, so his computer's copy is the one that counts if the server is lost. Because a bad change could sync to it too,
  we also keep one exported copy there that doesn't sync.
  The control store has no encryption of its own today, so this is new work.
- **If the host dies, the keys must not die with it.** The host key file dies with the host. The control-store
  backup is itself encrypted to the recovery key, so that key alone opens the backup and every project key in it.
  Losing both the host and the recovery key loses everything. Each hand-made restore starts by opening the key from that computer's copy with the server unreachable.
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
- **The same ledger holds each tenant's bytes in the backup bucket**: ordinary files and message bodies, until the keeper reports them gone.
  That gives the limit of [twice the storage quota](#a-limit-on-files-that-keep-changing). It only delays backups. It is never billed to the customer and never refuses an upload.
- **Reads are metered as bytes fetched from the provider**, not bytes sent to the client. Otherwise many
  tiny ranged reads would cost us more than we count. Past a monthly cap, reads are refused until it
  resets, the same way the bandwidth quota works.
- **Bill both during the waiting window** (decided by Joe, 2026-12-21: "Bill both."). After a move, the
  object's local copy stays on our disk until an index backup that names the move is confirmed and the
  copy is released: usually until the next nightly backup. Meanwhile the object is billed twice, as slow
  storage for the remote copy and as standard storage for the local bytes, because the local disk really
  is in use. The metering already works this way. `GET /projects/{id}/slow-tier` shows the window as
  `stored.awaiting_release_bytes`; the CLI and console list it apart from the slow estimate, noting
  that it is also billed as standard storage. No standard storage price is defined in code, so that
  line shows bytes only.
- The providers' own usage figures are compared with our totals daily. A gap means leaked segments or a
  metering bug.

## Deletion

- Deleting a slow object removes it from the index at once, and the existing sweeper then deletes the
  segment in every copy. A row stays in `garbage` until **all** confirm, so a provider outage can't leak bytes.
- **Deleting a project must not lose that list.** `garbage` lives in the project's index, which project deletion
  removes along with its directory. So first every remote segment id (live, pending and garbage) moves
  to a deletion queue in the control store that outlives the project, and only then is the directory removed. The
  project's mover stops first, or an upload in flight could land after its delete. The boot-time clean-up of
  unregistered projects and the purge that runs when a project is created must do the same. If the handover fails, they keep the directory. Without this we would pay for unreadable bytes forever.
- If MEGA is ever used, it removes deleted files at its next purge, not at once. What remains is ciphertext.
- **Backups follow their own rule.** Deleting a project writes a retire note for each of its items that a copy was ever started for: databases, mail, disks and files. Dropping
  one database or disk writes one for that item, while the project carries on. The notes wait in the same deletion queue until Virginia has
  them, so an outage can't lose one. The item's backup job stops first. A deleted file or mailbox simply isn't in the next copy.
- Deleting a project also destroys its data key on the host. Copies of the key survive in control-store backups and copy records, and the
  project's own locked backups survive too, until they all expire.
- The privacy text should say "gone within about 30 days", and **"about five weeks" for a deleted mailbox** or anything else inside a
  database, disk or mail tree, because those are checked weekly and the last good copy may hold it until the next check. Two things can make it
  longer, and both alert us: backups that keep failing, and mail waiting at the overwrite limit. A stopped keeper, or deletion switched off, also delays it.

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

| | Databases, mail, opted-in disks (backup in Virginia). A disk not opted in is lost; its project redeploys from the restored control store | Ordinary files (backup in Virginia) | Customer slow objects (one copy in Virginia; Oregon later) |
|---|---|---|---|
| OVH loses Beauharnois | Check the newest copy and restore it to a new server: about a day's changes are lost. If it is bad, try the one before. The newest one already checked can be a week old | Restore. About an hour of uploads is lost, and files that were waiting come back older or not at all | The Virginia copy is safe. Served once a server is rebuilt and the index restored; objects written since that index backup are lost |
| OVH loses Virginia | **No backup until re-made**, but live data is intact | The same | **Lost** once their local copies were freed; with a second copy configured, served from Oregon |
| OVH closes the account | **Lost, with the server** (accepted for now) | **Lost** (accepted for now) | **Lost**, unless a second company holds a copy |
| A bug in our server, or a break-in to a part that isn't root | Bad copies and false notes can be added, nothing deleted. A lie that lasts over 30 days can outlast the good copies | The same | Attacker can delete objects. **Not protected** |
| Someone breaks into jkbase-server, or gets root | Backups can be read. The newest good copies stay locked for about 30 days, then **can be deleted** | The same | Attacker can delete objects. **Not protected** |
| The OVH account login is stolen | Object lock stops file deletion, but closing the account is untested. Use two-factor login | The same | **Not protected** |
| A bug deletes data on the host | Restore a copy from the last 30 days | Restore the segments from Virginia within 30 days | **Not protected**, so deletion code needs the strictest review |
| Backups fail for weeks | The last good copy stays, and we are alerted after two days | The same. Files sent since aren't in any good index | – |
| A tenant hits the overwrite limit | Mail copies wait; the last good one stays | New versions wait; the last one sent stays | Counts toward their slow quota instead |
| The index is lost | – | Restore the newest hourly copy. Files written since it are lost | Restore the index backup. Objects written since it are lost. Objects moved since it are still on local disk |

With one copy of customer objects (the 2026-12-18 decision), losing Virginia loses every object whose local copy was already freed.

**So a copy is read back whole before its local one is freed** (`slow_remote::release`). After a confirmed index backup names
the move, each copy must answer a `HEAD` for its exact version with its sealed size, and then every sealed chunk is fetched
(ranged `GET`s of 4 MiB) and authenticated under the project's key. A copy that is gone, the wrong size or fails
authentication puts the object back on its local segments to move again; a provider that won't answer keeps the local copy
for the next round.

- **Why not the provider's checksums.** The upload already sends a Content-MD5 and a signed SHA-256, so the provider
  refuses anything but the bytes we read. What it reports afterwards (an ETag, or an `x-amz-checksum-*` header, which the
  trial didn't test on OVH) describes what it was sent, not what it holds now, so it can't catch damage at rest. A multipart
  upload's ETag isn't a digest of the bytes at all. Only reading the bytes back catches damage that keeps the size.
- **Its cost.** One retrieval of the sealed bytes per moved object: $4.06 per TB on Infrequent Access, about 0.03% more
  bytes than the plaintext. A check cut short by a provider error is paid again on the next round, and an object
  restored after a failed check is moved and read back again. An object overwritten or deleted before its release needs no
  check: nothing reads its copy any more, so its local segments are freed without asking the provider.

Until a new file's segment has reached Virginia and an index copy names it, it exists only on our server. That is why indexes are copied hourly.

## Trial results

OVH Virginia, 2026-12-17, made-up files, Infrequent Access unless noted:

- **Compliance lock works.** A locked version couldn't be deleted or have its lock shortened, and the lock could be extended.
  A bucket's default lock was applied to new files.
- **An add-and-read-only key works.** It couldn't delete a version, hide one behind a delete marker, or change the bucket's
  lock. By default it **could** set lock dates, so it needs an explicit Deny on `s3:PutObjectRetention` and
  `s3:PutObjectLegalHold`. Without it, an intruder could lock junk for years at our cost.
  With the Deny settled, the key could still upload in Infrequent Access, the bucket's default lock applied, and neither the host's key nor the owner's could delete the file.
- **The server key's whole policy** (approved 2026-12-21, tested the same day, below; to be added when the production buckets are set up). The first trial's key lacked two of these
  permissions and got a 403 on both calls, so a server with it would send nothing.
  - **Allow:** `s3:PutObject`, `s3:GetObject`, `s3:ListBucket`, `s3:ListBucketVersions`, `s3:GetBucketObjectLockConfiguration`.
  - **Deny:** `s3:PutObjectRetention`, `s3:PutObjectLegalHold`.
  - **Resources:** exactly `arn:aws:s3:::<bucket>` and `arn:aws:s3:::<bucket>/*`, for the backup bucket the key is for. Never a wildcard bucket. No
    delete, and no change to the bucket's lock. The nightly and hourly buckets each keep their own key.
  - **Why the listing and lock permissions:** the server lists versions to check that every file is there before a record names it, and reads the lock
    configuration before its first round. `s3:ListBucket` is there because S3 otherwise answers a missing file with a 403 instead of a 404, and the
    server never takes a 403 to mean "missing". When a call is refused, its log names the missing permission and the bucket.
- **That policy does what it should**, applied exactly as above to the trial bucket's server key on 2026-12-21:
  - **Works:** uploads in Infrequent Access (single and multipart), reads, listing versions (a just-uploaded version appears at once) and reading the bucket's lock configuration.
  - **Refused with a 403:** deleting (a version, by a delete marker, in bulk), setting retention or a legal hold, uploading with a lock date, changing the bucket's lock,
    suspending versioning, and any access to another bucket.
  - **A `HEAD` of a missing key or version gets a 404**, so a lost file is told apart from a refusal.
  - **It took about 8 minutes to apply:** the two new permissions were still refused 7 minutes after the change.
  - **Then it held steady:** 8 further rounds, about a minute apart, ran the same 21 checks each (9 calls that must work, 12 that must be refused). All 168 came out right.
- **OVH rejects `s3:GetObjectVersion` in a policy.** `s3:GetObject` was enough to read a version by its id.
- **Policy changes take minutes to apply.** One took 30 seconds, another between 3 and 6 minutes, the last about 8.
  Old and new rules can alternate meanwhile: uploads were refused now and then for about 3 minutes. The host must retry. **Setup must wait 10 minutes after any policy change,
  then test everything the key may and may not do, and trust the key only after several clean rounds in a row.**
- **The bucket owner's key can delete the host's files but can't read them or extend their locks by default.** With an explicit
  policy it could do both, and still couldn't shorten a lock. (That was the owner's own user policy: OVH has no bucket policies, as the second trial found.
  The keeper has its own key instead.)
- **Speed from our server:** 54 MB/s up and 61 MB/s down, with one 256 MB file each way in OVH Standard. That one read
  took 2 seconds to start.
- **Small reads from our server, Infrequent Access:** 12 reads of 64 KB started in 0.12 s (median, slowest 0.6 s); 12 reads of 1 MB from inside a
  64 MB file in 0.16 s (slowest 0.23 s). Each used a new connection. A few dozen reads in one minute say nothing about busy hours.

- **Second trial, 2026-12-17, with four keys of their own (owner, host, keeper, watcher):**
  - **OVH has no bucket policies** (every call returns 501). Each key is limited by its own user policy alone.
  - **The keeper's key isn't the bucket owner's:** list, read, read and extend locks, and delete. OVH has no `s3:DeleteObjectVersion`, so it needs
    `s3:DeleteObject`, which also lets it add delete markers. Those hide nothing a record names, because records name exact versions,
    and the keeper removes any marker it finds. It also needs `s3:GetBucketObjectLockConfiguration`, to notice a bucket whose default lock was changed;
    the trial's key didn't have it.
  - **Lock length can't be capped** (above). Extending locks is fast: about 530 files a second at 64 to 128 at once, with no throttling.
  - **The outside check's key works:** it can list and read lock dates, and gets 403 on reads, deletes, uploads and lock changes. Listings carry no lock dates,
    so it reads each file's retention, one request per file.
  - The client (`jkbase-s3`) and a full copy (`jkbase-backup`) passed their live tests against it: versions, ranged reads, multipart, locks
    the host can't change and the keeper can only extend, and a restore with only the recovery key.

## Order of work

1. **Trial: done** ([results](#trial-results)), including bulk lock extension and a restore with only the recovery key. Left: a restore of a
   real-sized encrypted backup, which the first hand restore in step 2 covers. Synthetic data only.
2. **Backups off the server**, one copy: the encrypting wrapper, keys and recovery key, copy records, **the keeper with its checks**, databases and the control
   store, then mail. One full restore by hand. *This unblocks real mail.* Then **ordinary files together with their indexes**, the overwrite limit
   and its ledger. Until that lands, customers' files have no backup, as today. The keeper deletes nothing until its rules have been tested against false notes and bad copies.
3. **Customer slow tier**: `RemoteSegments`, tiers in the index, mover, metering, quota, console and CLI,
   terms. Private first, then public.
4. **Tenant data-disk backups** ([design](disk-backups-design.md)), opt-in and billed, on the same path as step 2, turned on project by project. The projects
   the owner has chosen are opted in when this lands.
5. **Sync app**: its own design.

Steps 2 to 4 change the host's security boundary, so each gets the usual adversarial review.

## Decisions for Joe

Decided: OVH for everything, one remote copy now, and customer prices that assume at least two.

**For backups, all decided**

1. **The account.** Done: OVH project and API key, Virginia.
2. **The recovery key.** Decided: in Joe's end-to-end encrypted store, with a copy on his own computer.
3. **Keep backups 30 days** instead of the newest 14. Decided with the plan; OVH charges the same.
4. **Where the keeper runs.** Decided: on the production machine for now, as its own program, so it can move.
5. **Approving large deletions.** Decided: no. They send an email and go through.
6. **What is backed up.** Decided: managed services, the local object store and the control store always. Everything else opt-in, billed ([above](#what-is-backed-up)).

**Open before opt-in backups are sold** (not needed to build them)

- **Their price.** One copy costs about $4.06 per TB a month plus about 30 nightly copies' worth of churn for disks.

**Can wait for the customer tier**

7. **The customer price.** Decided 2026-12-18: $12/TB-month, reads $10/TB, 30-day minimum passed through.
8. **A copy outside OVH, or a separate account.** Decided 2026-12-18: neither for now. One copy in Virginia, in the existing
   account, isolated by bucket and narrowly scoped keys ([Decided](#decided)).
9. **Abuse.** Signed links only and small default quotas at first?

## Not verified

- OVH US's own contract terms on reselling, suspension and account closure. The terms quoted above are from OVH's international site.
- Infrequent Access in Oregon.
- That 10%, twice the quota and weekly checks are the right numbers. They are starting points, to adjust from real use.
- The price of MEGA's smaller plan (up to 750 GB), which might lower the starting cost. Its rate limits, and whether its
  access policies can express "add but never delete".
- Whether the server is on the same OVH account as the storage, and whether OVH allows a second account.
- The price of OVH's larger Backup Storage, Hetzner's server auction, and Scaleway's terms.
- How fast storage will grow. On 2026-12-17 the server held about 43 GB worth backing up: 19 GB of database backups
  (up to 14 nights), 14 GB of data disks and 10 GB of customer objects. One copy costs about $0.20 a month. Thirty
  nightly full copies of the databases and data disks would be roughly 485 GB, about $2 a month, plus about $0.30 for weekly checks.
  Disks are now opt-in, so by default only the database share of that is ours to pay.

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
