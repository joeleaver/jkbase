# After losing the whole server

`jkbase-server restore-control` puts the control store back on a new machine from its off-host copy
(`docs/cold-storage-tier-design.md`, "The life of a copy"). The control store is the server's own records: projects,
owners, domains, secrets, settings, every project's data key, and the list of what is backed up. It needs
only the recovery key; the lost machine's host key is not needed.

## The order

1. **The control store**, with this guide. Everything else is found through it.
2. **Databases.** There is **no command for this yet**: see "Databases" below.
3. **Files**, one project at a time, with `restore-files` (`docs/restore-files.md`).
4. Start the server, and have projects deployed again.

**Restore the files before the server starts if you can.** Once it runs, it backs up the empty stores too, and
the old copies age out: files can be restored for 30 days from their last nightly copy, 2 days for an hourly
one. If you must start sooner, stop it again for each `restore-files`.

## What you need

- A machine set up as a jkbase server, with the server **stopped and never
  started** on this data directory. If it has run, see "If there is a control store already".
- The backup config file and the bucket credentials it names. Keep a copy of both off the server. The config must
  have the same `recovery_recipient`; `host_key_file` names where the new host key goes.
- The slow tier's config, if one was used.
- The **recovery key**, as a file only you can read (mode 0600), or on standard input with `-`. Never put it in
  an argument. Delete it from the server when you are done.
- More than 1 GiB free where the data directory is, plus a few times the size of the control store.

Run every command as the server's user (root in production).

## Steps

1. Make sure nothing starts the server meanwhile:

   ```bash
   sudo systemctl stop jkbase-proxy-http.socket jkbase-proxy-https.socket jkbase.service
   ```
2. List the copies, newest first. This changes nothing and needs no key.

   ```bash
   jkbase-server restore-control --backup-config <file>
   ```
3. Restore the newest, or another by the version id in the list:

   ```bash
   jkbase-server restore-control --backup-config <file> --recovery-key-file <file or -> --newest
   jkbase-server restore-control --backup-config <file> --recovery-key-file <file or -> --version <id>
   ```

   Also pass `--data-dir` and `--domain` if the server's aren't the defaults. `--nightly-only` leaves the hourly
   bucket out if it can't be reached.

   It says when the copy was uploaded and taken and how much is in it, and asks you to type `restore`. **Check
   those numbers** (next section). `--yes` skips the question; without a terminal on standard input (a script,
   or a key piped in) it refuses unless `--yes` is given.
4. Keep the report: it lists the projects with database copies, those with files to restore, and those that
   must be deployed again.
5. Restore each listed project's files (`docs/restore-files.md`). The new host key opens the copies: no recovery key.
6. **Lift the hold** once every project's files are back, or given up:

   ```bash
   sudo rm <data-dir>/objectstore/.new-host-hold
   ```

   While that file is there, the slow tier deletes nothing for being unknown or queued for deletion. Without an index,
   every slow-tier object looks unknown, and removing the file early can delete the only copy of some. Leaving it
   costs only storage.
7. Start the server: `sudo systemctl start jkbase` (its sockets start with it). Point DNS at the new machine.
8. Have the listed projects deployed again. Their built images were on the lost disk.
9. Make sure a new control-store copy appears within a day (run step 2 again).

## What the recovery key proves

Copies are encrypted **to** the recovery key's public half, which is no secret. So opening one proves:

- it was meant for this recovery key, it is whole, and nobody changed it since it was encrypted.

It does **not** prove:

- **Who made it.** Anybody with the public keys and a credential that can write to the bucket could upload a
  control store of their own making, with their own projects, keys and domains in it. Bucket names, dates and
  version ids prove nothing either. That is why the command shows what is in a copy and asks. If the server may have
  been broken into, choose a copy from before that, by its upload date, which the provider sets.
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
| Backup catalogue, retire notes, deletions still to do, confirmations of index copies | kept |
| Public UDP/TCP ports | kept, but no longer tied to the old machine |
| Running and sleeping projects | "needs redeploy"; no VM address |
| VM addresses, VM snapshots, list of machines, what each was serving | dropped |
| Deployment history | dropped, as its files are gone; version numbers go on, none is used twice |
| Unfinished builds | marked failed |
| Local database backups | dropped, as their files are gone |
| Which database a project has | a new one, so an empty database's backups never push out the lost one's |
| Backup ledger | what the lost indexes named stays counted for 30 days, as it is still locked off-host |

A project whose files were backed up also gets an empty index, numbered past the lost one's. Without that, an old
backup's confirmation could be taken for a new one, and local files be deleted that no backup has.

**Lost, or to know about:**

- Everything changed after the copy was taken. **Keys and tokens revoked since then work again:** revoke them again.
- Mail that was waiting to be sent on the lost machine.
- What is only on the server's disk: TLS certificates (requested again; mind the issuer's limits with many
  domains), git repositories of push-to-deploy, logs, build caches, server configuration.

## Databases

A managed database's copies are off-host and stay listed in the restored control store, but **no command brings one
back to a new machine yet**. `jkbase db restore` reads only backups on the server's own disk. Until there is one:
a project deployed again starts with an **empty** database. Don't delete a project or its database while its
copies matter: that marks them for removal. Copies are locked for 30 days.

## If it stops halfway

**Run the same command again.** Until the last step nothing is live; that step is one rename or link, so the
control store is the old one or the restored one, never a mix. What a crash leaves in
`<data-dir>/control-restore` holds every secret of the platform. The next run deletes it; if there won't be one,
delete that directory yourself. If you give up after `.new-host-hold` was made, remove that too.

If it says a control store is there after a crash, the restore had finished: go on with step 5. The lists of
the report are gone then; run it again with `--replace` to see them.

If a project's index can't be numbered, there is a damaged one on this disk. Move that project's directory out
of `<data-dir>/objectstore` and run it again.

## If there is a control store already

It is refused unless you add `--replace`. The server must be stopped: the command checks the store's lock. The
old one is kept beside it as `jkbase.redb.replaced-<time>-<n>`, and the report says where. It holds secrets:
delete it when you no longer need it.

Use `--replace` with care where project data is still on the disk:

- **At its next start the server deletes the local files of every project the copy doesn't have.** Copy
  `<data-dir>` elsewhere first if in doubt.
- Restart the machine first, so that no VM of the old server is still running.
- Local files of projects the copy has are left alone, and their indexes go on from where they were.
