# Restoring a project's object store by hand

`jkbase-server restore-files` puts one project's object store back from an off-host copy
(`docs/cold-storage-tier-design.md`, "The life of a copy"). It replaces the whole store: anything written
after the copy was taken is only in the replaced store, which is kept.

A project's managed database isn't part of it: `jkbase-server restore-db` brings that back (`docs/restore-control.md`,
"Databases").

## Before you start

- **The server must be stopped** for the whole restore. The command takes the control store's lock, refuses
  while a server holds it, and keeps a server from starting meanwhile. Listing the copies needs that too. Every
  project is down meanwhile, and in-flight builds are lost.
- The control store (`jkbase.redb`) and the project must exist: they say which copies there are and whose
  they are. If the host is lost, restore the control store first
  (`docs/restore-control.md`).
- If the project was deleted, create it again under the same name and owner first. If its deletion is
  still finishing, start the server and let it.
- Disk, on the filesystem of `<data-dir>/objectstore`. The replaced store is kept, so there must be room for the
  copy beside it. See "Disk" below.
- Run it as the server's user (root in production), with the server's own configuration files.
- Use a `jkbase-server` **at least as new as** the server that sent the copies. The records of newer copies say whose
  they are, and an older build refuses such a record as one it can't read. The copy is fine: use a newer build.

## Disk

The command never takes the last 1 GiB, or the last 16,384 inodes. Above that it needs:

- every file of the copy, in whole blocks plus 1 KiB: a one-byte object takes 5 KiB with 4 KiB blocks, so a
  million of them about 5 GB;
- its largest file once more, sealed (up to 5 GiB). With more room it fetches up to 8 files at once;
- its index, or twice that when only the recovery key opens it (a deleted project's copy).

It checks this before fetching any object data; what an earlier run already fetched counts as there. That is an
estimate, so it also checks the free space before each file, and every second while files are arriving. If
something else is using up the disk, it stops, with the live store unchanged. What it fetched stays in staging and
takes room: free some elsewhere and run the same command again, or delete staging (see "If it stops
halfway") before starting the server.

A stop with files arriving can also leave scratch behind: up to 8 parts, sealed and partly or wholly opened,
and the copy's index, all in `<data-dir>/objectstore-restore/staging/<id>/scratch`. The next run empties it.
To get that room back sooner, delete that `scratch` directory, and only it, while the command isn't running;
that is safe whether or not `.index-restore` exists.

The 1 GiB is also what the control store grows into when the replaced files are counted, after the switch,
when nothing checks free space any more: about 156 MiB per million files of the replaced store. That fits up
to about 6 million (the default limit is 1 million objects per project). A project with more needs extra free
space on the filesystem of `<data-dir>`: keep about 160 MiB free per million files, so 1.6 GiB for 10 million.

## Which key

| Copy | Key |
|---|---|
| Of the project as it is now | the host key, already on the server (nothing to pass) |
| Of the project before it was deleted and made again | the recovery key |
| Made before the catalogue recorded index files | the recovery key |

Pass the recovery key on standard input with `-`, or as a file that belongs to the user the command runs as (root under
`sudo`) and that nobody else can read (mode 0600). Never put it in an argument. Don't leave it on the server afterwards.

## Steps

1. Stop the mail edge, if this machine has one, then the server **and its sockets**, or the next web request starts it again:

   ```bash
   sudo systemctl stop jkbase-mail-smtp.socket jkbase-mail-submission.socket jkbase-mail.service   # the mail edge
   sudo systemctl stop 'jkbase-proxy-*.socket' 'jkbase-mailbox-*.socket' jkbase.service
   ```

   "Unit … not loaded" means that there is no mail edge: go on.
2. List the copies. Hourly ones are listed for the 2 days their files last.

   ```bash
   jkbase-server restore-files --project <id> --backup-config <file>
   ```
3. Restore one, preferably one "checked good":

   ```bash
   jkbase-server restore-files --project <id> --backup-config <file> --slow-tier-config <file> \
     --record <name> [--recovery-key-file <file or ->]
   ```

   Also pass `--data-dir` and `--domain` if the server's aren't the defaults.

   It first says how old the copy is, and that anything written after it will be missing from the live store,
   then asks you to type the project's id. `--yes` skips the question; without a terminal on standard input (a
   script, or a key piped in) it refuses unless `--yes` is given.
4. Read the report (below). After losing the whole server, go back to `docs/restore-control.md`, step 6, now: other
   projects' files, the databases (`restore-db`) and DNS come before the server. Otherwise start it: `sudo systemctl start jkbase` (its
   sockets start with it). Once it answers, start the mail edge if you stopped one:
   `sudo systemctl start jkbase-mail-smtp.socket jkbase-mail-submission.socket jkbase-mail.service`.
5. Check the project's files. Then delete the replaced store, whose path the report gives. Nothing deletes
   it for you, and it isn't counted in anyone's quota.

## What it reports

- **"can't be restored":** files of the copy are gone or damaged off-host. Nothing was changed. Try another
  copy, or add `--allow-missing` to restore without the objects listed. A missing or damaged index always
  refuses the copy. Only two things count as gone or damaged: the provider saying it has no such file, or
  sending it whole with the wrong contents, 4 times. Any other failure stops the restore; run it again.
- **"MISSING their slow-tier copy":** the object is listed again but can't be read. The backup never held slow-tier
  bytes, so no other copy will help unless it is from before the object moved. The restore goes on.
- **"slow-tier copy not checked":** no `--slow-tier-config`, or the target didn't answer. The restore goes on.
- **"under the deleted project's key":** slow-tier objects of a deleted project, left out. Their key went with it.

## If it stops halfway

Ctrl-C says how things stand; a crash can't. Either way, **run the same command again.** Parts already fetched are checked again and reused. Until the last step the old
store is live and whole; the switch is one rename, so there is never a mix of the two.

While `<data-dir>/objectstore/.index-restore` exists, a restore is unfinished, the slow tier deletes nothing it doesn't
know, and only that same restore can run. Don't remove the file by hand: run the command again. It is safe even
if the server has run in between, because a store already switched in is never replaced by a rerun.

**If it can't go on** (the project was deleted meanwhile, the copy is gone, or the store it put in place
broke), end it:

```bash
jkbase-server restore-files --project <id> --backup-config <file> --abandon
```

That leaves the live store as it is: the old one if the switch hadn't happened, else the restored one, with
the replaced one kept where the report says. It then removes `.index-restore`, so another restore can run. It
works for a project that no longer exists. If the marker is another project's, the error names it; one this
command didn't write is never touched.

A restore refused before `.index-restore` was made leaves what it fetched in
`<data-dir>/objectstore-restore/staging/<id>`. Once no `.index-restore` is left, that directory can be
deleted.

## Undoing a restore

Only **before the server starts again**, and only if no `.index-restore` is left. Move the restored
store out of `objectstore/`, and the replaced one back to `objectstore/<id>`. Once the server has run on the restored
store, slow-tier objects that only the replaced one named may already be deleted.

## Afterwards

- Files that only the replaced store named stay locked off-host, so the owner is still charged for them for up
  to 30 days. Each is counted once, however many restores are made or ended with `--abandon`. A file already
  counted as leaving, and that the copy names again, counts twice until then.
- If they can't be counted one by one, because the replaced index can't be read (you may see redb's own panic
  message; the restore goes on), there was no store, or the project was deleted before `--abandon`, a bound is
  counted for 30 days instead: all the ledger held for the project, and every segment on the replaced store's
  disk that the restored one doesn't name. That can be more than is really locked, is added again by each such
  restore, and may hold up new backups of a project near its limit. It can be less in one case: a crash cut off an
  upload, the server started again, and the object was deleted or overwritten before the first backup passes
  after that start had checked the project. That upload is then counted nowhere until its lock runs out.
- A project made again has nothing off-host under its new key, so the next rounds send all of it again.
