# Restoring a project's object store by hand

`jkbase-server restore-files` puts one project's object store back from an off-host copy
(`docs/cold-storage-tier-design.md`, "The life of a copy"). It replaces the whole store: anything written
after the copy was taken is only in the replaced store, which is kept.

## Before you start

- **The server must be stopped** for the whole restore. The command takes the control store's lock, refuses
  while a server holds it, and keeps a server from starting meanwhile. Listing the copies needs that too. Every
  project is down meanwhile, and in-flight builds are lost.
- The control store (`jkbase.redb`) and the project must exist: they say which copies there are and whose
  they are. If the host is lost, restore the control store first.
- If the project was deleted, create it again under the same name and owner first. If its deletion is
  still finishing, start the server and let it.
- Disk: the copy's whole size and 1 GiB more, on the filesystem of `<data-dir>/objectstore`.
- Run it as the server's user (root in production), with the server's own configuration files.

## Which key

| Copy | Key |
|---|---|
| Of the project as it is now | the host key, already on the server (nothing to pass) |
| Of the project before it was deleted and made again | the recovery key |
| Made before the catalogue recorded index files | the recovery key |

Pass the recovery key as a file only you can read (mode 0600), or on standard input with `-`. Never put it
in an argument. Don't leave it on the server afterwards.

## Steps

1. Stop the server **and its sockets**, or the next web request starts it again:

   ```bash
   sudo systemctl stop jkbase-proxy-http.socket jkbase-proxy-https.socket jkbase.service
   ```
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
4. Read the report (below), then start the server: `sudo systemctl start jkbase` (its
   sockets start with it).
5. Check the project's files. Then delete the replaced store, whose path the report gives. Nothing deletes
   it for you, and it isn't counted in anyone's quota.

## What it reports

- **"can't be restored":** files of the copy are gone or damaged off-host. Nothing was changed. Try another
  copy, or add `--allow-missing` to restore without the objects listed. A missing or damaged index
  always refuses the copy.
- **"MISSING their slow-tier copy":** the object is listed again but can't be read. The backup never held slow-tier
  bytes, so no other copy will help unless it is from before the object moved. The restore goes on.
- **"slow-tier copy not checked":** no `--slow-tier-config`, or the target didn't answer. The restore goes on.
- **"under the deleted project's key":** slow-tier objects of a deleted project, left out. Their key went with it.

## If it stops halfway

**Run the same command again.** Parts already fetched are checked again and reused. Until the last step the old
store is live and whole; the switch is one rename, so there is never a mix of the two.

While `<data-dir>/objectstore/.index-restore` exists, a restore is unfinished, the slow tier deletes nothing it doesn't
know, and only that same restore can run. Don't remove the file by hand: run the command again. It is safe even
if the server has run in between, because a store already switched in is never replaced by a rerun.

A restore refused or given up leaves what it fetched in `<data-dir>/objectstore-restore/staging/<id>`. Once
no `.index-restore` is left, that directory can be deleted.

## Undoing a restore

Only **before the server starts again**, and only if no `.index-restore` is left. Move the restored
store out of `objectstore/`, and the replaced one back to `objectstore/<id>`. Once the server has run on the restored
store, slow-tier objects that only the replaced one named may already be deleted.

## Afterwards

- Files that only the replaced store named stay locked off-host, so the owner is still charged for them for up to 30 days.
  A file the ledger already counted as leaving, and that the copy names again, counts twice until then.
- A project made again has nothing off-host under its new key, so the next rounds send all of it again.
