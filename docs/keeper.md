# The keeper: looking after the off-server backups

The server sends encrypted copies to the backup buckets and can only add to them. `jkbase-keeper` is the
separate program that extends their locks, checks them and deletes the old ones. Why it is built this way:
[cold-storage-tier-design.md](cold-storage-tier-design.md), "The life of a copy" and "What the keeper trusts".

Checking a copy opens tenants' data, which only ever happens in a throwaway microVM: "The check VM" below. It checks
databases, files indexes, the control store, and the disks of apps and mail VMs. No disk is copied before the server's
copy job is there.

**Nobody is told by the keeper itself**, and the unit has no `OnFailure=`. The server reads the reports once it has
`keeper_report_key`, and a check outside it must ask what it found: "What the server does with a report", below. Until both
are set up, look at `systemctl status jkbase-keeper` or the log, or add an `OnFailure=` of your own.

## What one run does

1. Lists both buckets: every version, its lock, every record, note and part list. Records come first, then everything,
   so that a copy arriving meanwhile is told from one with files missing.
2. Extends locks: every kept copy, and all it names, to the day it may go. Never more than 30 days ahead.
3. Checks copies, within the day's limits (order: "Whose copies are checked first"). When the check of an item's newest copy comes
   to nothing, the older one that has waited longest gets a try in the same run.
4. Writes a signed report naming everything it is about to delete, with the day's alerts and email, then its own notes.
5. Deletes what that report names, **if `deletion = true`** and nothing below blocks it.
6. Writes a second report, of what really went, in place of the first.

With nothing to delete there is one report. Killed at any point, the next run carries on. Two runs at once are refused.

**Nothing goes untold.** Nothing is deleted before a report naming it is safely on disk, so no failure after that can hide it.
If the second report is never written, the first one stays, and the next run looks which of the versions it names have gone and
says so. One that is listed but can't be fetched is never said to have gone: it stays under `deleting` until a run can tell.
If the first can't be written, or the notes can't be saved, nothing is deleted that day.

**A report always fits,** whatever is in the buckets, or a server that was broken into could stop the reports with a million
junk copies. Each part has a size of its own: a run deletes at most a million files and what else it has room to name, and
the rest goes in later runs. Verdicts and alerts about the items known longest come first; the others are only counted.

**A copy that lost a file is bad the same day.** The report says so from the first run whose listing lacks the file, without
waiting for the copy's next check. What is kept still goes by the checks, and deletion stops (below).
Once the file is there again, the copy is due for a check and is good again if that opens it. The check waits for its owner's turn like any
other ("Whose copies are checked first"), so a sound copy may stay bad for some days longer; behind other copies of its item that are due,
a week or more. Going first would let files that come and go keep everyone else's copies unchecked. Until that check the copy stays bad, as of the
last run that missed something (or, if that run's clock was wrong, as of its last check). A check that comes to nothing is tried again
another day. Meanwhile the newest copy that is still called good is kept as well, however old, and if there is none, every copy that was
good and every one without a verdict.
The copies of an item that is retired aren't checked again: one that lost a file stays bad until it is deleted.

That a copy lost a file is remembered in the keeper's notes, and where those are lost or couldn't be saved, taken from the last report. If
neither could be written on the day of the loss, the next paragraph still holds.

**A file that was gone is read again,** whole, before a copy naming it is called good: what came back under its name may be something else.
Otherwise a project's parts are read back once a year. The state directory's `parts` file remembers every part and main file that was
read. A run whose listing is whole marks there each one the listing lacks, before anything tells of the loss. The mark
goes by the file alone, so it doesn't matter whether the copy's record or part list was gone too or couldn't be read, on which day each
comes back, whether that run was killed later, or whether the notes are lost. Once a marked file is listed again, every copy that names it is told
bad until a check, which reads that file and no other part that was there all along (the main file is read by every check). A copy whose part
list can't be fetched that day gets no verdict while anything is marked, and something nearly always is: also what the keeper itself deleted.
That means unknown, not bad: the server takes nothing back for it for three days (below). A mark stays until the file is read, or for 40 days, longer than any lock the keeper sets.

What this can't see:

- A file gone and back between two whole listings. A listing that failed or isn't whole marks nothing, nor does a run killed before that.
- A loss if the `parts` file is lost, or can't be read or marked: then it is removed, the report says so, and all parts are read again, each at its copy's next check.
  A copy that shows the loss is told bad all the same, but one whose record was gone too may be called good until that check. For an older
  copy that was good none is due, so there it may last as long as the copy.
- A record that comes back after more than 40 days in which no run saw everything: the mark has gone, and the old verdict may not have.

A listing that is wrongly empty, and taken for whole, marks everything: every copy is bad until all is read again, which may take many
days of `check_gib_per_day`.

**A copy of more than 3 million files** is more than this keeper has the memory to check. It gets no verdict, and the report says so.
Waiting doesn't help. It is a copy that never gets a verdict (below): nothing is lost by it and nobody else's deletions wait, but while the
project has no good copy its copies pile up. Build a keeper with a higher `MAX_PARTS` (`crates/jkbase-keeper/src/checks.rs`; about
400 bytes a file) and raise `MemoryMax=` in its unit to match.

**What it deletes:** a copy 30 days after its upload (2 days in the hourly bucket), but never the newest good copy of an
item. While none has passed, or each that did has lost a file since, it keeps the newest and every copy that has had no verdict. A deleted
project's copies go 30 days after its retire note. A file goes when its
lock is over and no copy still in the bucket names it.

**What stops all deletion** (locks are still extended, except when the clock is in doubt):

| In the report | What to do |
|---|---|
| not every item has been checked since the notes began | Wait. On the first run, or after its notes were lost, every item gets its turn first; a check that comes to nothing counts as one. Copies of a kind this keeper can't check hold it up until you **update the keeper** or add them to `discard_records`. |
| part of a listing or a lock couldn't be read | Nothing, if it is gone the next day. Otherwise check the key's permissions. |
| a record can't be opened | It is damaged, junk, or written by a newer server: then **update the keeper**. Nobody knows what it names, so nothing at all is deleted. If you are sure it is worthless, add `name@version`, as the report gives it, to `discard_records`. The same goes for a retire note (`t/…`) and for an odd name. |
| a copy names a **damaged** part list: it isn't there, or its bytes aren't what was sent | Nobody can restore that copy. Look for the cause. Deletion goes on by itself after 7 days in which at least 5 daily runs found it so and none could read it, or sooner if you add the copy to `discard_records`. The report names it daily for as long as the copy is there. |
| a copy names a part list this keeper **doesn't understand** | Perhaps a newer server's: **update the keeper**. This has no end of its own. If you are sure the copy is worthless, add it to `discard_records`. |
| a copy names a part list that **couldn't be fetched**, or the copies name too many files | Nothing, if it is gone the next day. If it lasts, check the key's permissions; if the copy is worthless, add it to `discard_records`. |
| a part list is there and wasn't listed | The provider's listing isn't whole. Nothing, if it is gone the next day; otherwise ask the provider. |
| a copy that was good now lacks files, or copies are gone whose locks still run | **Someone or something else is deleting.** Look into it before anything else. Once you know why a copy lost files and can do without it, add it to `discard_records`. |
| a report of what goes couldn't be written, or the keeper's notes couldn't be saved | Make room on the disk, or see who owns the report and state directories. |
| what an earlier run deleted isn't known yet | Nothing: it is settled by the next run whose clock is right, that can list both buckets and fetch the records in question. |
| no copies at all were found | Wrong bucket, or worse. |
| the clock disagrees with the provider's, or is before the last run | Set the clock. Until then no lock is extended either. The next run whose clock is right goes on as usual. Only if it still says "before the last run" with the clock right (the provider's was wrong too, or an older keeper noted a wrong time): move the `notes` file away, and everything is checked again. |

**What `discard_records` does:** that object's own faults no longer stop deletion. A record or note that can't be opened is
then deleted when 30 days old, unless the provider wouldn't serve it, as then it may be sound. A copy that could be opened is still kept by the same rules as any other, with all it can be
seen to name.

**Junk can stop deletion.** The server's key can upload anything, so a broken or broken-into server can write records nobody
can open. That costs money, as old copies stay, but loses nothing. The alert names each object (the first 20, and how many).

A copy that can't be checked (below) no longer counts as unchecked, and isn't tried again. The control store's copies can
be named too: `control-store@version`.

**Objects you know of.** An object under a name none of our programs writes is left alone, never deleted, and fails every
run. For one you put there yourself (a locked test object), name it in the config, at the end of the file:

```toml
[[expected_names]]
name = "setup-test/hello"   # the exact name, in either bucket
until = "2027-01-23"        # a UTC day, required: from then on it is reported again
```

Until that day the log only says it is there. Any other unknown name is reported as before. **The name covers every
version of it in both buckets,** and the server's key can upload more: the log's count of versions is the only sign, so keep
the day near. A keeper from before this
setting refuses a config that has it: take it out before going back to one.

**A copy that never gets a verdict:** its check hangs, dies, runs out of memory, or the copy is of a format newer than this
keeper. It is never called good or bad, and nothing is concluded from how often it was tried.

- **Told:** the report has a line for each such item every day, with the newest such copy, the reason and since when, until a copy
  of the item is good or you give those up.
- **Kept:** while the item has no good copy, or only ones that lost a file since, all its copies without a verdict stay, also past their 30 days, as any of them may be
  the only one that restores. The report says how many. Nobody else's deletions wait for that.
- **It ends** when a check works: once a copy is good, the older ones go at their time, or up to 30 days later, when their locks run out:
  a kept copy's lock is extended like the newest good one's, from the day a check of the item first came to nothing.
  So mend the cause (update the keeper, give the VM more memory). If a database can't be checked at all, its copies pile up, one a day:
  `run --dry-run` names each one kept for this, to add to `discard_records`. Its newest copy stays all the same.

**A kind of copy this keeper can't check** at all is told daily too, but only its newest copy is kept; older ones go after their 30 days,
or each new kind would pile up. On the first run, or after lost notes, it holds up all deletion, as an older copy may be the last good
one: update the keeper, or add its copies to `discard_records`, which ends the wait and deletes nothing by itself.

## Whose copies are checked first

Customers may have any number of databases, and a check that comes to nothing can take ten minutes and more. So the order is:

- **The control store first, every day.**
- **Then the owners in turn, not their databases.** Everyone with something due stands in one line. A turn is 1/24 of the day's hours
  or bytes, and what was under way at its end; then its owner goes to the back. New owners join at the back. An owner's items go by
  how long they have waited.
- **Within an item,** a copy that lost a file and is whole again comes after the others that are due. Once it has waited a week it goes
  before them, one such copy a week.
- **Large copies get through.** One item gets no more than a quarter of the day until the others had their turn. If it needs more, its
  owner keeps the place in line, and the first in line each day has the whole day.
- **Copies that hang wait for the others.** Items whose last check came to nothing stand in a place of their own, and share a quarter
  of the day's hours until all others had their turn. So does an older copy that is whole again and hangs, behind a newer one that doesn't.
- **The day is used up** while anything is due.

So how long an owner waits depends on how many others have something due, and never on how many databases those have: usually it is the
same day, at the very worst two days for each other owner and two more. Accounts aren't limited, so one person with many counts as
many owners. An item whose records name no owner, as those of a project without one, counts as an owner.

That is how long an owner waits for a turn. If copies of an item were lost and are whole again, its turns go to those too, so its newest copy
can wait longer, a few weeks if every day is full. It does get its check. A copy that is whole again can take longer still to be good: files that
were gone are read first, and what of that doesn't fit in one turn waits for the item's next turn for such copies, a week later if every
day is full. With room for one check a day, an older copy with one lost part was good after two weeks instead of one.

If the time isn't enough, the report says how many items are overdue for a check, and which, with for how many days, as far as there is
room. Then raise `check_hours_per_day` or `check_gib_per_day`. Until its turn comes, an item keeps every copy that might be the good one.

## Keys

Five secrets, none shared with the server:

| File | Made with | Its other half |
|---|---|---|
| `identity` | `new-key --kind keeper` | `keeper_recipient` in the server's backup config |
| `signing` | `new-key --kind signing` | `keeper_report_key` in the server's backup config, which checks reports with it |
| the recovery key, **never on the server** | `new-key --kind recovery` | `recovery_recipient` in the server's backup config |
| `nightly`, `hourly` | at the provider | one key per bucket, below |

`new-key` writes the private half to a new file only you can read, never over an existing one, and prints only the public
half, as the line for the config. It needs no config, no network and no root.

**Make the recovery key on your own computer:**

```bash
cargo build --release -p jkbase-keeper
target/release/jkbase-keeper new-key --kind recovery --out ~/jkbase-recovery.key   # never inside the checkout
```

Put the printed line in the server's backup config and store the file as the design says ("Encryption and keys"). To check
a stored one against the config later:

```bash
jkbase-keeper public-key --kind recovery ~/jkbase-recovery.key
```

A keeper's key given as a recovery key, or the other way round, is refused.

The same file is what `restore-control`, `restore-disk`, `restore-db` and `restore-files` take as `--recovery-key-file`.

The server's host key is made the same way (`--kind host`), on the server. It has no public half.

**The provider's keys.** Each has a policy for its one bucket: `s3:ListBucket`, `s3:ListBucketVersions`,
`s3:GetObject`, `s3:GetObjectRetention`, `s3:PutObjectRetention`, `s3:DeleteObject` and
`s3:GetBucketObjectLockConfiguration`. The last lets it notice a bucket whose default lock was changed. Never
`s3:BypassGovernanceRetention` or `s3:PutBucketObjectLockConfiguration`. Don't add `s3:GetObjectVersion`: OVH refuses
the whole policy with it, and `s3:GetObject` is enough to read a version.

## Install

Nothing installs or enables the keeper for you.

```bash
sudo useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin jkbase-keeper
tools/install-keeper-check.sh      # builds and installs the keeper, the check VM and the units
sudo install -d -m 0750 -o root -g jkbase-keeper /etc/jkbase-keeper
sudo install -d -m 0700 -o jkbase-keeper -g jkbase-keeper /etc/jkbase-keeper/keys
sudo -u jkbase-keeper jkbase-keeper new-key --kind keeper --out /etc/jkbase-keeper/keys/identity
sudo -u jkbase-keeper jkbase-keeper new-key --kind signing --out /etc/jkbase-keeper/keys/signing
# The provider's two keys: AWS_ACCESS_KEY_ID=… and AWS_SECRET_ACCESS_KEY=…, one per line.
sudo install -m 0600 -o jkbase-keeper -g jkbase-keeper /dev/null /etc/jkbase-keeper/keys/nightly
sudo install -m 0600 -o jkbase-keeper -g jkbase-keeper /dev/null /etc/jkbase-keeper/keys/hourly
```

The script also turns on the check VM's socket. It starts nothing else, and doesn't enable the keeper. If the state directory
or the engine's layers are on a spinning disk, it caps the I/O of both units there (`10-disk.conf` in each unit's `.d`), with
the builds' numbers ([build-io-priority-design.md](build-io-priority-design.md)): 60 MiB/s and 120 requests a second each way.
Run it again after moving either to another disk. If it can't tell which disks they are on, it warns and leaves a cap set earlier as it is.

`/etc/jkbase-keeper/config.toml`, owned by root, mode 0644:

```toml
endpoint = "https://s3.example.com"
region = "region"
bucket = "nightly-bucket"
credentials_file = "/etc/jkbase-keeper/keys/nightly"
identity_file = "/etc/jkbase-keeper/keys/identity"
signing_key_file = "/etc/jkbase-keeper/keys/signing"

deletion = false          # the switch

# With their defaults:
# state_dir = "/var/lib/jkbase-keeper"
# report_dir = "/var/lib/jkbase-keeper/reports"
# check_gib_per_day = 200
# check_hours_per_day = 6   # more than 16 counts as 16, and the log says so
# keep_free_gib = 20      # left free on the state directory's disk
# check_mem_mib = 2048    # the check VM's memory; see "The check VM" before raising it
# check_socket = "/run/jkbase-keeper-check.sock"
# discard_records = []

[hourly]                  # endpoint and region default to the ones above
bucket = "hourly-bucket"
credentials_file = "/etc/jkbase-keeper/keys/hourly"
```

Without `[hourly]` the keeper never looks at an hourly bucket: if the server has one, its copies pile up. The log says so.

Then look before turning it on. A dry run lists what would be extended and deleted, and changes nothing. The unit makes its
state directory, so run it once first:

```bash
sudo systemctl daemon-reload
sudo systemctl start jkbase-keeper.service        # deletion is off: this extends locks and reports
sudo -u jkbase-keeper jkbase-keeper run --dry-run
sudo systemctl enable --now jkbase-keeper.timer
```

**Turning deletion on:** wait until the reports no longer say that items are unchecked, read a dry run, then set
`deletion = true`. **Turning it off** again is the thing to do whenever something looks wrong: locks are still extended, and
nothing goes. It takes effect at the next run; to stop one that is going, also `systemctl stop jkbase-keeper.service`.

## The check VM

Each copy is opened in a Firecracker microVM of its own, which has no network and ends with the check. Why it is safe:
[cold-storage-tier-design.md](cold-storage-tier-design.md), "How a copy is opened". The keeper asks for one on
`/run/jkbase-keeper-check.sock`; systemd then starts `jkbase-keeper-check@.service`, which runs it as a throwaway user.

`/usr/local/lib/jkbase-keeper-check` holds all it is made of, owned by root: `start` (the helper the unit runs), `check.ext4`
(the guest: one static binary, and the `e2fsck` it runs on disks), `firecracker` and `vmlinux`. A database is opened by the engine in
`/var/jkbase/baselayers`, the one a restore on this machine would use, so shipping a new engine needs nothing here.
`tools/build-e2fsck.sh` builds that `e2fsck` from the pinned upstream release, and again only when that script changes. It needs the network, `curl`, `tar` with gzip, a C compiler,
`make`, `strip` (binutils), `file` and glibc's static library (`libc.a`); on Debian and Ubuntu: `curl build-essential file`.
If a build fails, nothing is replaced: the script says so, and the keeper and check VM installed before go on working.

**After every update of jkbase, run `tools/install-keeper-check.sh` again:** the guest only knows the index layouts and control-store
tables of the version it was built from, and answers "could not tell" about newer ones. `tools/deploy-server.sh` does it by itself on a
machine that has the keeper. While the keeper runs, the script changes nothing, says so and exits with 75: then run it by hand
afterwards. It holds the keeper's own lock and stops its timer meanwhile, so no run starts on half an install; one that came due
starts right after. `tools/install-keeper-check-test.sh` tries this under made-up names.

### After going back to an older server

The control store then has tables the older server doesn't know. It copies them whole and marks the copy with how many there were
(`snapshot_unknown_tables` in the copy's `backup_state` table), so backups go on. Two limits:

- **Only tables of text keys to bytes or to whole numbers,** the two kinds jkbase has so far. With any other kind, or a multimap table,
  there is **no control-store copy at all** until a newer server runs: the log names the table, and after two days the server
  alerts. (With a table it knows as another kind, the older server doesn't even start.) The same goes for a server from before it could copy unknown tables.
- **A check VM as old as that server can't judge such copies.** The report says every day that the newest one tried "couldn't be
  checked: it has a table …", and none of them counts as good. The last good copy stays however long that lasts. **The newer ones don't: with a good copy there, they
  go at their time, 30 days after their upload (2 days in the hourly bucket).** So after a long time on the older server the only copy
  sure to stay is the last one found good. If that one was checked while the newer server ran, it has the table too, and only
  a server that knows it restores it.

So **leave the newer keeper and check VM in place when going back:** they know the tables, and check the copies as always.
`tools/deploy-server.sh` installs those of the commit it deploys, also an older one: afterwards run `tools/install-keeper-check.sh` from a
checkout of the newer one.

- **Will the older server take the newer keeper's reports?** Surely if `git diff <older> <newer> -- crates/jkbase-backup/src/report.rs` is
  empty. If it refuses them, it says so, no copy is lost or called good by that, and the older keeper must do.
- **Between the two installs the older keeper may start a run that was due.** The second install then changes nothing and exits 75:
  repeat it once that run is over. If the older keeper couldn't read the newer one's notes, it has set them aside as
  `notes.damaged` and checks every copy again, deleting nothing meanwhile. That looks alarming, but is safe.

**Disk:** while a copy is checked, `/var/lib/jkbase-keeper/work` holds the copy and the VM's scratch disk: three times the copy and
512 MiB for a database, its full size (holes included) and 16 MiB for an app's disk, one and a quarter of a mail VM's and 1 GiB, and one and a quarter of it and 256 MiB for the others. Without that much above `keep_free_gib` the copy isn't checked.

**Memory:** if the report says a check ran out of memory, raise `check_mem_mib`, and `MemoryMax` with it, to 256 MiB more:
`sudo systemctl edit jkbase-keeper-check@.service`.

**Time:** a check gets 10 minutes, and another second for every 2 MiB of a database or a disk or 256 KiB of the others, at one processor's worth
of work and, on a spinning disk, within the cap above. Under that cap a database is read and written at a few MiB of its size a
second. On a development machine with a fast disk, starting and ending the VM took about 0.4 s, a 64 MiB index
1.2 s and a 550 MiB database 7 s, nearly all of it processor time. With 256 MiB of memory instead of 2048, a 130 MiB index took 5 s and the same database 10 s.

**A mail VM's disk** gets the disk's time, 10 minutes for the mail server, a second for every 8 MiB to read its whole store, and in the monthly
full check a second for every 2 MiB: 2 h 54 min in full for a disk of 8 GiB. On a development machine a mailbox of 60,000 letters (662 MiB, 131 of
them its store, on a disk of 8 GiB) took 28 s in full and 8 s in part, and under the cap above 77 s and 58 s. Its files lay in a row, which those of a
mailbox in long use don't. By reckoning, not by trial: at three requests a letter, a full disk of 8 GiB is read whole in its time if its letters are 24 KiB
or more on average, and any with up to 300,000 letters. Contacts, events and notices whose answers are too large for one page were read with 512 MiB of memory as with 2048. The
server is the one in `/var/jkbase/baselayers`. If the report says it is too old for a store, ship the current mail layer to this machine.
A good copy's verdict says what was looked at, and "the newest changes may be missing, amount unknown" (in the report also
`newest_may_be_missing`) if the end of the store's log is unreadable. A copy taken in the middle of a write is so, and is no fault; a log that lost its end
looks the same, and nothing in the copy tells which. `whole_store` in the report says that the whole store was read and calendars, contacts and files were listed; without it, only mail was. Read isn't proven right: the store's tables have no checksums of their own yet, so an altered value that still reads well, and that has no checksum itself, isn't noticed (`managed-mailboxes-design.md`, §7). Night after night, look at the VM's disk. A server from before these fields refuses a report that has one: update the server before the keeper. **A keeper from before them can't read notes that have one:** put back after a good mail check, it moves its notes
to `notes.damaged` and starts without them, so every copy is checked anew, and the turns, losses and dates in them are gone. "too large to list" in a good copy's words counts
calendar entries, contacts or the like that were read with the store and not looked at one by one; the report then has no `whole_store`. A mailbox
too big to be read whole in its time gets a check of some of its letters instead, and the verdict says "some". "Its log has a gap near its end" now and then may be such a write too; night after night, look at the VM's disk.

**A disk found bad:** the reason in the report says which it is. If files are missing or their bytes are wrong, only this copy was damaged, after it was taken.
If its file system or journal is, the app's live disk probably is too, as a copy is the disk as it was at one moment: its new copies will be bad as well.
Either way the last good one stays. `jkbase backup` tells the owner that the newest copy can't be used, and that the disk may be damaged if that goes on, never the reason.

**Memory running out on the host:** the kernel ends the check VM first, then the keeper, before any tenant's VM. The copy is
tried again the next day.

**What went wrong** is in the keeper's report, and in `journalctl -u 'jkbase-keeper-check@*'`. `tools/keeper-check-onbox.sh` tries good
and damaged copies of every kind, and misbehaving guests, in real VMs on a development machine, and looks from inside the unit for anything of the host's.

## What the server does with a report

Every 15 minutes the server reads the keeper's `report_dir` and looks at everything that should be backed up. In its backup
config (`--backup-config`), before any `[section]`:

```toml
keeper_report_key = "…"                                 # the line `new-key --kind signing` printed
# keeper_report_dir = "/var/lib/jkbase-keeper/reports"  # the default
watch_token_sha256 = "…"                                # for the check outside the server, below
# set_aside_items = []                                  # "Not in the catalogue", below
# offer_disk_backups = false                            # apps' data disks; take it out before going back to a server that doesn't know it
```

A server started before the keeper's first run alerts that the keeper's reports can't all be used, as there is no report
folder yet. The alert goes at the first look after that run, within 15 minutes of it.

Without `keeper_report_key` the server starts, says so in its log and status, and reads no reports: no copy is ever called
good, so slow storage never frees a local file on the strength of a backup, and nobody is told if the keeper stops. If
`watch_token_sha256` is set all the same, that is an alert naming the missing setting: the outside check would otherwise hear
for ever that all is well.

A key, path or hash that can't be right stops the start, and so does any entry of `set_aside_items` that isn't `<item>@<time>`: one
passed over in silence could be the one you meant. The error names the entry.

- **A report counts once, in order.** The signature, the bucket, the number (above the last one taken, also after a restart)
  and the time (at most 14 days old, not to come) must be right. Anything else changes nothing and is shown as refused.
  A file that couldn't be read is tried again every time. The server holds a report in memory about twice while it checks it,
  so half a gigabyte for the largest it takes (256 MiB, some ten million files).
- **A verdict counts for the very copy it names:** its record and version must be in the server's own catalogue, of the
  project as it is registered now. Which index sequence that copy held comes from the catalogue, never from the report.
- **A copy counts as there until a report gives cause to doubt it:** it was deleted, it was about to be, or its main file isn't
  among those listed. From then on it is nobody's last good copy, and the restore commands' lists say so. It is called gone only
  once a report says it went. If the keeper has seen it since, it counts again. The server can look for the main file only of
  copies whose row in its catalogue names it. Rows from before that was kept don't: a file lost from such a copy shows only when
  the keeper finds the copy bad.
- **Good is what the last whole report calls good.** A copy that one gives no verdict on is unknown until the next one does.
  **A report that couldn't see everything** (a listing cut short, a record or part list not served) takes nothing back by leaving a copy
  out: a good one stays good until such reports have gone on for three days, so a copy really missing isn't called good for
  long. If a report says that it went, or is about to, that ends it at once. One found bad stays bad until a later check finds it good.
- **A run that deletes writes two reports.** The server may see both, only the second, or, if the run was cut off, only the
  first. Its email is told once, also if the deletion takes several runs and the email says the same each time but for the date.
  While the keeper can't save its notes, the email may come every day: a repeat is a nuisance, one left out would be a loss.
  If the first is still the last word after 36 hours, that is an alert.
- **A copy found bad, or gone while it was the newest, leads to a new one**: the next round sends one, within the day's
  limit. The owner sees it in `jkbase backup`, the operator below. The new copy leaves out files already stored, so if one of *those* is what is
  damaged, the next copy is found bad too, and it needs a person.
- **The control store's copies** aren't in the catalogue, so the server remembers which version it sent last. That one counts
  as gone if a report says so, and as perhaps gone if it is about to be deleted, or if a whole report has no verdict on it any
  more but has a good one on an older copy. That last check seldom applies: it needs two runs that find the same version sent
  last, and a new one is sent at least daily. A newest copy that somebody else deleted before a run saw it raises no alert;
  the next daily copy takes its place. For one that counts as gone or perhaps gone, the next round sends one new copy. The
  alert stays until the next run's report, so that a check once a day sees it.

**Seeing how it stands**, for the operator: `jkbase backup-status --admin-token …` (`GET /backup/status`), logged in
(`jkbase login`; any account) as the other admin commands are. The last report,
what has no good copy, how much each bucket holds, what stops deletion, large deletions, and every alert.

**What is an alert:** no valid report for 3 days; something never copied two days after it was due, with no new copy for two
days, or no good one for ten; a bad copy; a newest copy that is gone, or may be; whatever the keeper itself reports; a
large deletion (for three days); a report refused; the server not having looked for two hours, or having failed to. Each goes away by itself once its cause is gone, but
for the next section's.

**Mail isn't covered yet:** the server has no list of what mail to back up, so mail never copied is no alert. Once a
copy of it has been sent it counts like everything else.

### Not in the catalogue

"The keeper has alerts about N things that aren't in the server's catalogue": there are copies of something this server knows
nothing of. After an older control store was restored that is expected of whatever was first copied since: the server has
begun new copies of what still exists, and the old ones stopped. Otherwise somebody else writes to the bucket.

`jkbase backup-status` lists each, as `<item>@<when its newest copy arrived>` if none came for two days.

1. **After a restore, look for what is missing here:** a project made after that control store was saved. These copies may be
   all there is of it. A newer control-store copy, if there is one, knows it: [restore-control.md](restore-control.md).
2. **If copies still arrive, find out who sends them.** This can't be set aside. If it isn't this server, change the bucket's keys.
3. **Once nothing is missing,** put the line from the status into the backup config, and restart the server when it suits:

   ```toml
   set_aside_items = ["0123456789abcdef0123456789abcdef@1790000000"]
   ```

It is then no alert, but still counted in the status. If another copy arrives it is an alert again, though maybe not that day:
as soon as the keeper has anything to say of it, such as no good copy, and at the latest two days after that copy, if no newer
one came. Nothing is deleted: the keeper goes on keeping the last good copy.

### How a person hears

The server sends no email. Each alert is an error in its log about once a day, which nobody is told of. What tells someone is a
check that runs elsewhere, asks once a day, and fails loudly:

```bash
curl -sS --max-time 30 -w '\n%{http_code}\n' -H "Authorization: Bearer $WATCH_TOKEN" https://api.example.com/backup/watch
```

| Answer | Meaning | The check |
|---|---|---|
| `200` `{"alerts":[]}` | The server looked, and nothing is wrong. | passes |
| `200` `{"alerts":["…", …]}` | Each needs a person. | fails, and shows them |
| `503`, `Retry-After: 60`, `{"alerts":["the server just started and hasn't looked at its backups yet"]}` | It looks a minute after it starts. | asks again every minute; fails if it is still so after 15 |
| `404` | Wrong token, no `watch_token_sha256`, or backups are off. | fails |
| anything else, or nothing | | fails; it may ask again first, as for `503` |

Only a `200` with an empty `alerts` is good. A first look that takes over 15 minutes becomes a `200` with an alert.

The alerts are the server's own fixed sentences with counts and times in them, never a project, a name or the keeper's words:
those are in the server's log and in `jkbase backup-status`. The CDN's alarms are among them, each beginning with "the CDN:"
([cdn-operations.md](cdn-operations.md), "Alarms"). Make the token with `openssl rand -hex 32`, keep it only where the
check runs, and give the server its hash (`printf %s "$WATCH_TOKEN" | sha256sum`). It opens nothing else.

## Living with it

- `systemctl status jkbase-keeper` and `journalctl -u jkbase-keeper`. A run ends with an error if there is anything to look
  at, and each reason is one line in the log and in the report.
- **Large deletions** go through without asking, but the report carries an email the same day, which the server shows and
  the outside check is told of, up to 30 days before anything goes: over 10% of the items or bytes, or over twice the usual
  day's growth. No email is lost to a crash; it may come twice, of two runs.
- "An earlier run was cut off, or got no clear answer" means the report before didn't have the last word on what was deleted.
  This one has.
- **Moving it to another machine:** its keys and `/var/lib/jkbase-keeper`. Without the notes it deletes nothing until it
  has checked every item again.
- `/var/lib/jkbase-keeper/work` holds a copy's plaintext while it is checked. The next run clears what a killed one left.
