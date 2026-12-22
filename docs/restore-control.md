# After losing the whole server

`jkbase-server restore-control` puts the control store back on a new machine from its off-host copy
(`docs/cold-storage-tier-design.md`, "The life of a copy"). The control store is the server's own records: projects,
owners, domains, secrets, settings, every project's data key, and the list of what is backed up. It needs
only the recovery key; the lost machine's host key is not needed.

## The order

1. **Shut the old machine out** (step 1 below), even if it looks dead.
2. **The control store**, with this guide. Everything else is found through it.
3. **Databases.** There is **no command for this yet**: see "Databases" below.
4. **Files**, one project at a time, with `restore-files` (`docs/restore-files.md`).
5. Move DNS, start the server, and have projects deployed again.

**Restore the files before the server starts if you can.** Once it runs, it backs up the empty stores too, and
the old copies age out: files can be restored for 30 days from their last nightly copy, 2 days for an hourly
one. If you must start sooner, stop it again for each `restore-files`.

## What you need

- A machine set up as a jkbase server, with the server **stopped and never
  started** on this data directory. If it has run, see "If there is a control store already".
- The backup config file. Keep a copy off the server. It must have the same `recovery_recipient`;
  `host_key_file` names where the new host key goes.
- The slow tier's config, if one was used.
- **New** credentials for the buckets both name, made at the provider for this machine.
- The **recovery key**, as a file only you can read (mode 0600), or on standard input with `-`. Never put it in
  an argument. Delete it from the server when you are done.
- The data directory on one filesystem, `objectstore/` in it included: things are put in place by renames.
- More than 1 GiB free where the data directory is, plus a few times the size of the control store.

Run every command as the server's user (root in production).

## Steps

1. **Shut the old machine out, for good.** At the provider, make new credentials for this machine, for the backup
   buckets and the slow tier's, and put them in the files the configs name. Then **revoke the old machine's**. Keep
   the old machine off: cancel it, or at least disable its `jkbase` services before it can start.

   Why: once a day the server deletes slow-tier objects that no index on *its* disk names and that are more than
   24 hours old. If the old machine comes back with working credentials, the files this one has moved to the slow
   tier are such objects, and it **deletes the only copy of them**. It would also run every project a second time.
2. Make sure nothing starts the server here meanwhile:

   ```bash
   sudo systemctl stop jkbase-proxy-http.socket jkbase-proxy-https.socket jkbase.service
   ```
3. List the copies, newest first. This changes nothing and needs no key.

   ```bash
   jkbase-server restore-control --backup-config <file>
   ```
4. Restore the newest, or another by the version id in the list. **Don't take one uploaded after the server was
   lost:** the server didn't make it.

   ```bash
   jkbase-server restore-control --backup-config <file> --recovery-key-file <file or -> --newest
   jkbase-server restore-control --backup-config <file> --recovery-key-file <file or -> --version <id>
   ```

   Also pass `--data-dir` and `--domain` if the server's aren't the defaults. `--nightly-only` leaves the hourly
   bucket out if it can't be reached.

   It says when the copy was uploaded and taken and how much is in it, and asks you to type `restore`. Check the
   dates and numbers, and know what they can't show (next section). `--yes` skips the question; without a terminal
   on standard input (a script, or a key piped in) it refuses unless `--yes` is given.
   **Go on only if it printed "Restored the control store".** Whatever else happens, it says which control store the
   machine has now and what to do next; see also "If it stops halfway". Don't start the server meanwhile: on an
   empty control store it deletes the project files it finds.
5. Keep the report: it lists the projects with database copies, those with files to restore, and those that
   must be deployed again.
6. Restore each listed project's files (`docs/restore-files.md`). The new host key opens the copies: no recovery key.
   Where that guide says to start the server, don't yet: come back here.
7. **Lift the hold** once every project's files are back, or given up:

   ```bash
   sudo rm <data-dir>/objectstore/.new-host-hold
   ```

   **If files were set aside** (the report says so), first put back what is still needed of them ("If there is a control
   store already"). Slow-tier objects that only a set-aside index names are deleted once the hold is lifted.

   Every run of the command puts that file there first, and only you remove it, also when the run fails.
   While it is there, the slow tier deletes nothing for being unknown or queued for deletion. Without an index,
   every slow-tier object looks unknown, and removing the file early can delete the only copy of some. Leaving it
   costs only storage. A server that runs with it warns in its log at every start and once a day, and after a week
   logs an error.
8. **Move DNS to this machine, and wait until it is seen, before starting the server.** That is the platform's own
   names, and the domains tenants pointed at the old address: keep that address if the provider can move it, else
   tell the tenants. The certificates were on the lost disk, so the server asks for new ones as soon as it starts. For
   a name that still points at the old machine that fails, and each failure uses up the certificate issuer's
   limits, and the tenant's own allowance, for hours or days.

   ```bash
   dig +short <domain> @1.1.1.1
   ```
9. Start the server: `sudo systemctl start jkbase` (its sockets start with it).
10. Have the listed projects deployed again. Their built images were on the lost disk.
11. Make sure a new control-store copy appears within a day (run step 3 again).

## What the recovery key proves

Copies are encrypted **to** the recovery key's public half, which is no secret. So opening one proves:

- it was meant for this recovery key, it is whole, and nobody changed it since it was encrypted.

It does **not** prove:

- **Who made it.** Anybody with the public keys and a credential that can write to the bucket could upload a
  control store of their own making, with their own projects, keys and domains in it. Bucket names, dates and
  version ids prove nothing either, and nor do the numbers the command shows: somebody who can open a genuine
  copy, or read the server, can change one key in it and leave every count as it was. What does help is the upload
  date, which the provider sets: a copy uploaded **after the server was lost** isn't the server's, and if the server
  may have been broken into, choose one from before that.
- **How old it is.** The server writes the time into each copy, and the command refuses one whose own date is
  more than a day from its upload: an old genuine copy uploaded again would bring back deleted projects and
  revoked keys. `--accept-age` overrides that. Copies made before the server wrote the time need it too. A
  forger can write any date.

A copy that is damaged, cut short, for another key or not a control store is an error. The command never moves on
to an older one by itself: choose it with `--version`.

## What is kept and what isn't

**Every data key** is opened with the recovery key and encrypted again under the new host key, then read back from
the disk and compared, before anything goes live. If one fails, all that failed are named and nothing is
installed. A key not yet confirmed off-host stays so until the next backup. The host key file is made if there
is none, readable only by its owner; an existing one is used and never overwritten.

| In the restored store | What happens |
|---|---|
| Projects, owners, domains, secrets, settings, quotas, usage, API tokens, mail records | kept |
| Backup catalogue, retire notes, deletions still to do, confirmations of index copies | kept; an item marked "no copy yet" loses the mark, as one may have been made since |
| Public UDP/TCP ports | kept, but no longer tied to the old machine |
| Running and sleeping projects | "needs redeploy"; no VM address |
| VM addresses, VM snapshots, list of machines, what each was serving | dropped |
| Deployment history | dropped, as its files are gone; version numbers go on, none is used twice |
| Unfinished builds | marked failed |
| Local database backups | dropped, as their files are gone |
| Which database a project has | a new one, so an empty database's backups never push out the lost one's |
| Backup ledger | what the lost indexes named stays counted for 30 days, as it is still locked off-host |
| Backup-limit alerts and notices not yet sent | kept, with who was already told: a limit reached before is not reported twice |

A project whose files were backed up also gets an empty index, numbered past the lost one's. Without that, an old
backup's confirmation could be taken for a new one, and local files be deleted that no backup has.

**Lost, or to know about:**

- Everything changed after the copy was taken. **Keys and tokens revoked since then work again:** revoke them again.
- Mail that was waiting to be sent on the lost machine.
- **Restored files count twice against their owner's backup limit for up to 30 days:** once as the lost index's
  copies, still locked off-host, and once as the new one's. New backups of an owner near the limit may wait until
  then. Nothing is lost by it, and it ends by itself.
- What is only on the server's disk: TLS certificates (requested again; mind the issuer's limits with many
  domains), git repositories of push-to-deploy, logs, build caches, server configuration.

## Databases

A managed database's copies are off-host and stay listed in the restored control store, but **no command brings one
back to a new machine yet**. `jkbase db restore` reads only backups on the server's own disk. Until there is one:
a project deployed again starts with an **empty** database. Don't delete a project or its database while its
copies matter: that marks them for removal. Copies are locked for 30 days.

## If it stops halfway

**Keep the server stopped and run the same command again.** Until the last step the control store that was there, if
any, stays in use; that step is one rename or link, so it is the old one or the restored one, never a mix.

- **An error, or Ctrl-C:** it says which control store is there now. "Nothing is restored" means that it put back
  whatever it had moved, or names what it couldn't. Put right what the error says, and run it again. The new host key
  stays, and the next run uses it.
- **A crash, a kill or a lost machine** says nothing. Run it again. It first deletes `<data-dir>/control-restore`,
  which holds every secret of the platform; if you won't run it again, delete that directory yourself.
- **If it says a control store is there already, after a run that was cut off:** either that run had finished, or a server
  was started here and made an empty one. Don't guess: run it again with `--replace` and the same copy
  (`--version <id>`). Both end in the restored store with a new report. That is safe after some files are restored,
  too. But if a server has run on the restored store since, what it recorded is then only in the store that is kept.
- **Leave `.new-host-hold` where it is.** It is there from the first run on, so a server started by mistake deletes nothing
  from the slow tier. Remove it before step 7 only if you give up on the restore to go on with the control store that
  was there, that store is this server's real one, and its projects' files are all in place (next point).
- **Files in `<data-dir>/set-aside-*`** after a run that was cut off may belong to projects of the store that is there now:
  a run takes back only what it moved itself, but names every such directory. If you restore, leave them: the report
  names them again. If you go on with the old store, move each back to its old path before the server starts, an empty
  object store that is in the way first moved out.
- **If a project's index can't be read**, there is a damaged one on this disk. Move that project's directory out of
  `<data-dir>/objectstore` and run it again.
- **If it dies without an error, or for want of memory, with `--replace`**, the store being replaced may be too
  damaged to read. Try `--set-all-aside` (next section). If it dies without `--replace`, the copy may be
  forged: choose another.

## If there is a control store already

It is refused unless you add `--replace`. The server must be stopped: the command checks the store's lock. Restart
the machine first, so that no VM of the old server is still running. The old store is kept beside the new one as
`jkbase.redb.replaced-<time>-<n>`, and the report says where. It holds secrets: delete it when you no longer need it.
If files were set aside, keep it as long as them: it may have the only keys to what they have in the slow tier.

**What happens to project files on this disk.** A project id can be deleted and taken again by somebody else. If that
happened after the copy was made, the files here under that id are the new owner's, and the copy gives the id back
to the old one. So for each project:

| The project is | Its files, database, git repository, images and logs here |
|---|---|
| in both stores, and the same one | stay; its index goes on from where it was |
| the same one, but its data key was made after the copy | the command refuses: see below |
| in both under the same id, but registered anew in between | set aside |
| in only one of the stores, or in neither | set aside |

**Set aside** means moved, never deleted, to `<data-dir>/set-aside-<time>-<n>/`, under the path each had. The question
lists the ids first, and the report says where they are. The server doesn't look there, and nothing deletes them:
they are other people's data, so delete them once nobody can need them. They count against no quota. Slow-tier objects that
only a set-aside index names are **deleted after the hold is lifted**.

**If the copy lacks a data key that files here need,** what those files have in the slow tier could never be read again, so
the command refuses and names the projects. Choose a copy uploaded later: a key is used only once a copy has it. If
no such copy is left and the store that is here doesn't work, add `--set-all-aside`; the store that is kept has the key.

**If files that must be set aside are on another filesystem** (a mount or a symbolic link in the data directory), the command
refuses and names them. Move them out of the data directory yourself, and keep them as you would keep those set aside.

**If the old store can't be read, or is gone while project files are here,** nothing says whose the files are, and the
command refuses. Add `--set-all-aside` to have every project's files set aside, without reading the old store.
Then restore them from their copies like any others.

**To give a project its files back** from there, only if you know they are that very project's, before the server starts:

1. For its object store, move the empty one out of `<data-dir>/objectstore/<id>` first.
2. Move each thing back to its old path, as in
   `mv <data-dir>/set-aside-<time>-<n>/objectstore/<id> <data-dir>/objectstore/<id>`.
3. **Run the restore again with `--replace`** and the same copy (without `--set-all-aside`). It numbers the index
   that came back past the old copies; without that the server could delete local files no backup has.
