# After losing the whole server

`jkbase-server restore-control` puts the control store back on a new machine from its off-host copy
(`docs/cold-storage-tier-design.md`, "The life of a copy"). The control store is the server's own records: projects,
owners, domains, secrets, settings, every project's data key, and the list of what is backed up. It needs
only the recovery key; the lost machine's host key is not needed.

## The order

1. **Shut the old machine out** (step 1 below), even if it looks dead.
2. **The control store**, with this guide. Everything else is found through it.
3. **Apps' disks**, all at once, with `restore-disk`, for the projects whose disks are backed up (step 6 and "Disks" below). **Before the
   databases:** one that shared its app's disk comes back with it.
4. **Databases**, all at once, with `restore-db`: it puts the others' backups on this machine (step 6 and "Databases" below).
5. **Files**, one project at a time, with `restore-files` (step 6 and `docs/restore-files.md`).
6. Move DNS, start the server, and have projects deployed again.
7. **Each project's owner** then restores its database from the backup that waits for it (step 11).

**Restore the files before the server starts if you can.** Once it runs, it backs up the empty stores too, and
the old copies age out: files can be restored for 30 days from their last nightly copy, 2 days for an hourly
one. If you must start sooner, stop it again for each `restore-files`.

**Disks and databases: count on 30 days from a copy's upload,** so a little under 30 from the loss. Until then the provider deletes it for
nobody; after that it may be gone. A backup that `restore-db` has put on this machine has no such limit, but **may then be the
only copy**, on one disk ("If an owner can't be reached" below).

## What you need

- A machine set up as a jkbase server, with the server **stopped and never
  started** on this data directory. If it has run, see "If there is a control store already".
- The backup config file. Keep a copy off the server. It must have the same `recovery_recipient`;
  `host_key_file` names where the new host key goes.
- The slow tier's config, if one was used.
- **New** credentials for the buckets both name, made at the provider for this machine.
- The **recovery key**, on standard input with `-`, or as a file that belongs to the user the command runs as and that
  nobody else can read: under `sudo` that is **root**, so `sudo install -o root -m 0600 <key> <file>`. Never put it in an
  argument. It is the private half of `recovery_recipient`: a text file with one line `AGE-SECRET-KEY-PQ-1…`; lines that start
  with `#` are comments.
- **No host key.** The lost one isn't needed, and the command makes a new one at `host_key_file`: 32 random bytes in base64,
  readable only by its owner.
- A `jkbase-server` **at least as new as** the server that sent the copies. The records of newer copies say whose
  they are, and an older build refuses such a record as one it can't read. The copy is fine: use a newer build.
  This goes for `restore-disk`, `restore-db` and `restore-files`.
- **For the control store itself, at least as new as the newest server that ever ran on it,** which may be newer than the one that made
  the copy: after going back, the older server copies tables it doesn't know and marks the copy. `restore-control` refuses
  a copy with a table it doesn't know, or knows as another kind, names the table and writes nothing: what is in it may be about the
  lost machine, and leaving it out would lose it. No option overrides that. The copy is fine: use a newer build. (A build from before copies
  were marked says "use the version that made it" instead; that one may be too old as well.) With a build that knows
  them all, it says how many tables the copy's maker didn't know.
- **Such copies may not have been checked,** and only the last good one is kept longer than 30 days ([keeper.md](keeper.md),
  "After going back to an older server").
- What the server needs to run projects, which no copy has and any new server gets: `base-rootfs.ext4`, `baselayers/` and
  `toolchains/` in the data directory, and the kernel and Firecracker in `--fc-dir`.
- The data directory on one filesystem, `objectstore/` in it included: things are put in place by renames.
- More than 1 GiB free where the data directory is, plus a few times the size of the control store; and room for every disk
  at its full size ("Disks").
- **What no copy has, kept elsewhere or made again by hand:**
  - The server's environment (`/var/jkbase/.env` and any other `EnvironmentFile`: ACME email, mail
    settings), the secret files it names (`/var/jkbase/secrets/`: DNS provider token, admin token) and its unit drop-ins (`/etc/systemd/system/jkbase*.service.d/`).
  - `/etc/jkbase*`: the backup and slow-tier configs above, with new keys, and the mail sender's key if mail is used.
  - With `--build-mirror`, the mirror's CA: make a new one with `tools/gen-build-ca.sh`, put its key in `<data-dir>/build-ca/`,
    then rebake the toolchains with it (`tools/rebake-toolchains.sh --ca <ca.crt>`): baked for the old CA, they can't fetch packages.

Run every command as the server's user (root in production).
`restore-control`, `restore-db` and `restore-disk` refuse anyone else, whose files the server couldn't open. The control
store's owner tells them who that is; on a machine without one, the data directory's.

**"… belongs to uid …, not to you"**, and you are the server's user:

- It names `jkbase.redb`: the control store was put there by another user. `sudo chown root <data-dir>/jkbase.redb`, if
  root is who the server runs as.
- It names the data directory: there is no control store in it, or this build is an older one, which always asks for the
  directory's owner. An admin who made it at setup still has it. Give it to the server's user for the restore, the directory
  alone and not what is in it, and give it back afterwards:

```bash
stat -Lc %u <data-dir>           # note it
sudo chown root <data-dir>      # not -R
# … the restore …
sudo chown <uid> <data-dir>
```

## Steps

1. **Shut the old machine out, for good.** At the provider, make new credentials for this machine, for the backup
   buckets and the slow tier's, and put them in the files the configs name. Then **revoke the old machine's**. Keep
   the old machine off: cancel it, or at least keep its server from starting, as step 1 of ["One app's disk"](#disks) does.

   Why: once a day the server deletes slow-tier objects that no index on *its* disk names and that are more than
   24 hours old. If the old machine comes back with working credentials, the files this one has moved to the slow
   tier are such objects, and it **deletes the only copy of them**. It would also run every project a second time.
2. Make sure nothing starts the server here meanwhile, and that no mail is judged against a store that is being replaced:

   ```bash
   sudo systemctl stop jkbase-mail-smtp.socket jkbase-mail-submission.socket jkbase-mail.service   # the mail edge
   sudo systemctl stop 'jkbase-proxy-*.socket' 'jkbase-mailbox-*.socket' jkbase.service
   ```

   "Unit … not loaded" means that this machine has no mail edge: go on. Sending servers try again for days, so stopping it loses
   nothing.
3. List the copies, newest first. This changes nothing and needs no key.

   ```bash
   jkbase-server restore-control --backup-config <file>
   ```
4. Restore the newest, or another by the version id in the list. **Don't take one uploaded after the server was
   lost:** the server didn't make it.

   **An older one knows less:** projects, and copies of disks, databases and files, made after it was taken are not in it. The report may
   then say "0 projects have copies of their files" although there are some at the provider, and `restore-files` and
   `restore-db` don't list them either. The names in the bucket don't say whose a file is, so only a control store uploaded
   later can tell. If one is there, the report says so: restore it with `--replace` before going on. Not if
   you chose the older one because a newer one was damaged or refused.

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
5. Keep the report: it lists the projects with a copy of their app's disk, those that lost a database, those with files to
   restore, and those that must be deployed again, as far as the restored control store knows (step 4).
6. With the server still stopped, bring back the disks, the databases' backups and the files, in this order. The new host key opens the
   copies: no recovery key. Pass `--data-dir` and `--domain` as before if the server's aren't the defaults.

   **Disks**, all of them. If it says that one failed, see "Disks" below, and run it again.

   ```bash
   jkbase-server restore-disk --backup-config <file> --all
   jkbase-server restore-disk --backup-config <file> --mail --all   # the mail servers' disks
   ```

   **Databases**, all of them but those that came back with a disk, which it names and passes over. Keep what it prints: the last part has one command per project, for step 11.

   ```bash
   jkbase-server restore-db --backup-config <file> --all
   ```

   If it says that one failed, see "Databases" below, and run it again. What is placed already is left as it is.
   For a large database it also prints a `size = "<n>GiB"`: step 10 needs it.

   **Files**, for each project the report lists: first list the copies, then restore one, the newest that isn't "checked BAD".

   ```bash
   jkbase-server restore-files --project <id> --backup-config <file>
   jkbase-server restore-files --project <id> --backup-config <file> --slow-tier-config <file> --record <name>
   ```

   What it asks and reports is in `docs/restore-files.md`. Where that guide says to start the server, don't yet: come
   back here.

   **Then delete the recovery key from this machine**, if you put it there as a file. Only the copies of deleted projects and very old
   ones still need it.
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

   **With many custom domains, raise the pace for this day.** Certificates for tenants' domains are ordered from about 5
   minutes after the start, and paced so that no tenant can use up the issuer's limit: at best 40 at once and then one every 3
   minutes, but for one owner at most 15 in 3 hours and 20 a day. So 300 domains of many owners take about 13 hours, and 50 of one
   owner more than 2 days. Until a domain has its certificate, HTTPS to it fails. For more than about 40 domains, or 15 of one
   owner, set in the server's environment before step 9:

   ```bash
   TENANT_ACME_ORDERS_PER_3H=250             # default 60; Let's Encrypt allows 300, the platform's own included
   TENANT_ACME_RENEWAL_RESERVE_PERCENT=0     # default 33
   TENANT_ACME_MAX_SHARE_PERCENT=100         # default 25
   TENANT_ACME_ORDERS_PER_DAY=250            # default 20, per owner
   ```

   Take them out again, and restart the server, once the certificates are there.

   **In a drill, use `--acme-staging` or a test domain.** Let's Encrypt gives 5 certificates a week for the same names, and a
   drill with the real ones uses up what a real loss needs.
   **If this server has a CDN** (`JKBASE_CDN_KEY_FILE`): it is held after this restore. Projects whose zone is right at the provider go on serving
   as soon as the server runs; nothing else of it does before `jkbase cdn resume`. Have the provider's dashboard and the operator's list of zones at
   hand, and go through [cdn-operations.md](cdn-operations.md#after-restoring-the-control-store) right after step 9. **If you put back a whole disk or
   data directory instead of using this guide**, delete `<data-dir>/cdn-mark` before the start, or the server can't tell that it is a copy.
9. Make sure the check before each start is there (`ls /usr/local/sbin/jkbase-start-check`; if not, run
    `sudo tools/install-start-check.sh`), and that the server and the mail edge are builds at least as new as the lost
    machine's: an older one can lose mail that the restored store promises, and the check refuses it (`docs/start-check.md`).
    Start the server: `sudo systemctl start jkbase` (its sockets start with it). Once it answers, start the mail
    edge if this machine has one: `sudo systemctl start jkbase-mail-smtp.socket jkbase-mail-submission.socket jkbase-mail.service`.
10. Have the listed projects deployed again. Their built images were on the lost disk. A database starts **empty**, and so does
    the disk of an app, unless `restore-disk` put it back: then the app starts as after a power cut when the copy was taken.

    Tenants who deploy by `git push` just push again, with the same token: the push makes the repository anew and builds. It
    sends the whole history, though, and more than 256 MiB of it is refused; then they use `jkbase deploy`.

    **First make room for a large database.** While it is restored, its disk holds the backup twice over, and a disk is 1 GiB
    unless the project says otherwise: a backup of more than about 400 MB doesn't fit, and the restore fails. For
    each `size` that step 6 printed (2.5 times the backup's size, in whole GiB):

    - Before deploying, the owner sets at least that in `jkbase.toml`, plus what else the app keeps on that disk (with the
      default tier, database and app share one):

      ```toml
      [database]
      size = "5GiB"
      ```

      If it sets `[volumes] size` too, a co-located database's disk gets the sum of both.
    - The project's storage quota (16 GiB by default) must have room for all its disks at full size, and its files. If it hasn't,
      the disk is made smaller **without a word** (only a project that sets `[volumes] size` has its deploy refused instead). Raise it before the deploy, with the server's admin token in
      `JKBASE_ADMIN_TOKEN`:

      ```bash
      jkbase quota --project <id> --set-storage-gib <n>
      ```

    If it was deployed too small, set both and deploy it again, then restore: the disk grows, and the backup is still there.
    A disk never shrinks again.
11. Have each project's **owner** restore its database, logged in as the owner, with the command that step 6 printed for it.
    You can't do it for them: these commands take only the owner's login.

    ```bash
    jkbase db backups --project <id>
    jkbase db restore <backup-id> --project <id>
    ```

    `db restore` asks for the project's name to confirm, as it overwrites the database.

    The backup was taken when the lost server took it, so `db backups` lists it by that date. Restoring replaces what the new
    database holds by then: do it before the project is used.

    **The command waits and says how it ended:** "Restore complete", or the reason why it failed, and then it exits non-zero.
    `jkbase db backups` shows how the last restore ended, also to an owner who didn't wait; a CLI from before this says only that
    the restore *started*. One that a restart of the server cuts off counts as failed. The server's log has more on the cause than
    the owner is told:

    ```bash
    sudo journalctl -u jkbase | grep "managed-db restore"
    ```

    Every restore has a last line there: "complete", "failed", or "ended, but may have been skipped" (below). For one that the server's end cut off, the next start writes it.

    After a failure the backup is still there: put the cause right and restore it again. The owner looks at the data first, as a
    restore that fails late may have replaced it. Restoring the backup that was restored last undoes what was written since,
    like any other. The one exception is a database machine that still runs from before a server update: it may skip that
    backup, so the command says that the restore **may have changed nothing** and exits non-zero. Deploy the project, then
    restore the backup again.
12. Make sure a new control-store copy appears within a day. Listing them (step 3) changes nothing and may be done while the
    server runs.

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
| Local database backups | dropped, as their files are gone; `restore-db` brings them back from off-host |
| Which database a project has | a new one, so an empty database's backups never push out the lost one's |
| Backup ledger | what the lost indexes named stays counted for 30 days, as it is still locked off-host |
| Backup-limit alerts and notices not yet sent | kept, with who was already told: a limit reached before is not reported twice |

A project whose index was backed up under a number also gets an empty index, numbered past the lost one's. Without that, an old
backup's confirmation could be taken for a new one, and local files be deleted that no backup has. An index is numbered once
something of it moved to the slow tier: a project of which nothing did gets none, and needs none.

**Lost, or to know about:**

- Everything changed after the copy was taken. **Keys and tokens revoked since then work again:** revoke them again.
- **Disk backups turned off since then are on again, and billed;** those turned on since are off. As the operator, look at `disk`
  in `GET /projects/<id>/backup` for each restored project (it is left out where they are off and not offered), and ask the owners
  of those that are on whether they still want them.
- **Files that server apps wrote to their own disks, where disk backups were off: lost for good.** No copy has them, a deploy gives
  an empty disk, and `restore-db` brings back only the database, also where it shared the app's disk. The control store doesn't say
  which of these projects had such files, so the report can't: tell the owners.
- What an app with disk backups wrote to its disk after the last copy, normally up to a day's.
- Mail that was waiting to be sent on the lost machine.
- **Restored files count twice against their owner's backup limit for up to 30 days:** once as the lost index's
  copies, still locked off-host, and once as the new one's. New backups of an owner near the limit may wait until
  then. Nothing is lost by it, and it ends by itself.
- What is only on the server's disk: TLS certificates (requested again, which takes time with many
  domains: step 8), git repositories of push-to-deploy (tenants push again: step 10), logs, build caches, and the server's
  configuration and mirror CA ("What you need").

## Setting up disk backups

Owners can turn on a nightly off-server copy of their app's data disk once you offer it. In the server's
`--backup-config` file, set

```toml
offer_disk_backups = true          # the default is false
```

and restart the server. It reads the file at boot, and stops on a setting it can't use.

- **Before you turn it on:** the backup bucket needs its rule for unfinished uploads, which the server can't check
  ([cold-storage-tier-design.md](cold-storage-tier-design.md), "Setting up a backup bucket"), and the keeper should be
  running to check the copies ([keeper.md](keeper.md)).
- **Look for** `off-host backups of data disks` in the server's log, with `offered=true`. A warning that the
  server's disks can't be copied means they aren't.
- **What it takes:** each copy needs free room for the disk's image and at least a fifth of the file system left free.
  A disk is read at 30 MB/s, on top of `read_limit_mb_per_s`, for 15 minutes at most, so more than about 27 GB in use
  isn't copied. A running app pauses twice per copy.
- **Price:** owners agree to it when they turn it on. It is fixed in the code (`jkbase-common`, `disk_backup::PRICING`).
- **Mail servers' disks are copied whether or not you set this**, as soon as backups are configured.
- **To stop offering it:** set it back to `false`. Nobody's app disk is copied, nothing is billed, and the copies there
  are stay. Take the line out before going back to a server that doesn't know it: it would refuse the config.

## Disks

`jkbase-server restore-disk` puts an app's data disk back from its off-host copy, for projects whose owner turned disk backups on.
It checks the copy against its hashes, and never opens the file system on it: that is the tenant's. The server must be stopped, also to
list the copies.

```bash
jkbase-server restore-disk --backup-config <file>                                  # how each project's disk stands
jkbase-server restore-disk --backup-config <file> --all                            # the newest copy of each lost disk
jkbase-server restore-disk --backup-config <file> --project <id>                   # one project's copies
jkbase-server restore-disk --backup-config <file> --project <id> --newest
jkbase-server restore-disk --backup-config <file> --project <id> --record <name>   # that one
```

- **`--all` leaves alone** every project that has a disk here, and says so. It also names those with no disk and no copy to take, and why.
- **`--newest` and `--all` pass over** copies known to be bad or gone, and say so if a newer one was. A copy that only turns out to be
  damaged or gone when it is fetched is an error for that disk, never a silent step to an older one: choose that with `--record`.
- **Only with `--record`:** a copy from before the owner turned backups off, and, with `--accept-bad` too, one found BAD.
  A deleted project's copy is always refused, also for the same owner.
- **Room:** all disks together at their **full** size, since their apps may fill them. If that doesn't fit, nothing is placed: make room, or
  put the most needed back one by one with `--project`.
- **Every app starts anew,** as after a power cut when the copy was taken: a memory snapshot that is here is deleted. After
  `restore-control` the app needs a deploy first (step 10).
- **A database that shared the app's disk is back with it,** of the same moment as the files. `restore-db --all` passes over it, and gives
  both times and the command to bring its own copy back all the same: for a database on the disk that doesn't open. The owner's
  `jkbase db restore` then replaces what the disk has. If there is any doubt that the disk holds it, `restore-db` places the backup,
  which changes nothing by itself.

**One app's disk, on a server that works** (say the app destroyed its data). Nobody's app can be reached while the server is stopped, but
only this project's VM is ended for it. The machine isn't restarted:

1. Stop the server, and keep it from starting by taking its unit away:

   ```bash
   sudo systemctl stop 'jkbase-proxy-*.socket' 'jkbase-mailbox-*.socket' jkbase.service
   sudo mv /etc/systemd/system/jkbase.service /etc/systemd/system/jkbase.service.off
   sudo systemctl daemon-reload
   systemctl is-active jkbase.service                          # must not say "active": else stop it again
   ```

   Stopping alone isn't enough: the mailbox ports' sockets would start the server at a reboot, and so does a mail edge whose unit file
   is from before PR 347 (`Wants=jkbase.service`) whenever it starts anew itself. `disable` doesn't help against that, and `systemctl mask` refuses a unit whose file is in
   `/etc/systemd/system`, where `tools/provision.sh` puts it. Until step 4 those sockets fail to start, which is as it should be.
2. List the copies, choose, and replace. It asks for the project's id (`--yes` skips that). A database that shares the disk goes back
   with it.

   ```bash
   jkbase-server restore-disk --backup-config <file> --project <id>
   jkbase-server restore-disk --backup-config <file> --project <id> --newest --replace
   ```

   A VM can outlive the server and still write to its disk. With `--replace` the command ends that one VM, once the copy is fetched and
   checked, and frees its disk. No other VM is touched. Until then an error leaves it running; after that the command says that it
   was stopped, and it runs again only once the server does. What the app hadn't written to its disk by then is lost, also to the kept disk.
3. **See that no VM is on a deleted disk,** here and before every other start of the server or restart of the machine in this section:

   ```bash
   sudo losetup -a | grep '\.img.*(deleted)'
   ```

   Each line is a disk, of any project, whose file was deleted or replaced. What is on it is nowhere else, and **a start or a restart destroys
   it.** Unless you know that nobody needs it, save it first, as below. Go on once that is done for every line.
4. Put the unit back, and start the server. That starts its sockets too, the mailbox ports' as well:

   ```bash
   sudo mv /etc/systemd/system/jkbase.service.off /etc/systemd/system/jkbase.service
   sudo systemctl daemon-reload
   sudo systemctl start jkbase
   ```

**If it says "the disk's VM is stopped, but the disk is still in use"** (or "is in use"): the project's VM is gone, all else runs on, and its disk
is the one it had. Run the command again: the end of a VM can take long on a slow disk. If it says so again, restart the machine as below.
If it says **"the disk's VM couldn't be stopped"**, do the same.

**If it says "the disk is in use" and "Nothing was stopped", or that there is no disk under its name:** something but the project's own VM has
the disk, or that couldn't be told. It says what:

- **A disk that was deleted or replaced** ("there is none under its name any more", or a device "is on another file"): a VM may still run on it,
  and what is on it is nowhere else. **Neither start the server nor restart the machine before it is saved.** Look first, which changes nothing.
  `/dev/loop<n>` is the device that the command, or step 3, names; `<id>` is the file's name without `.img`, and for a mail disk without `.mail` too.

  ```bash
  pgrep -af '/<id>/firecracker\.sock'                         # the app's VM; the mail server's: /sys/fs/cgroup/jkbase-mail/<id>/cgroup.procs
  sudo ls -lL /proc/<pid>/fd | grep '^b'                      # the devices it has open
  ls /sys/block/loop<n>/holders                               # what is on top of the device
  ```

  **Go on only if** one device is named for the disk, there is one process, its devices include `7, <n>` (`ls` may put more spaces between), and the last command prints nothing.
  **Else stop:** the newest data may be in another device, and a copy of this one can lack it and still compare as the same. Leave all as it is,
  the server stopped and the machine on, and get help from somebody who knows Linux block devices. Nothing is lost while you wait.

  Copy the device to a file. It is a tenant's file system: never mount it. `<another path>` is a new directory for each disk, on a real drive (`df` must not say
  `tmpfs`), **not in `<data-dir>`, `/tmp`, `/run` or `/dev/shm`**: a restart or the server's start deletes what is there. It needs more room than the size
  that `blockdev` prints, and twice that on the file system of `<data-dir>`, as every project's disk grows there.

  ```bash
  sudo blockdev --getsize64 /dev/loop<n>
  df -hT <the directory that the new one goes in>
  sudo mkdir -m 700 <another path>
  sudo kill -STOP <pid>                                       # hold the VM, and leave it held
  sudo dd if=/dev/loop<n> of=<another path>/<id>.img bs=4M conv=sparse,fsync status=progress &&
    sudo cmp /dev/loop<n> <another path>/<id>.img && echo same
  ```

  The copy is as after a power cut. **Only when it says "same" is the disk saved:** then the restart below. After any error of `dd` it isn't, whatever `cmp`
  would say by itself: the drive may not have taken what memory still shows. Until then nothing is lost: delete the file and copy again, elsewhere if
  there was no room or the drive failed, or get help. If `mkdir` says that the directory exists, take another: it may hold a disk saved before. Afterwards the file is the only one: keep it until its owner has what they need.
- **A backup of it was cut short** (the server was killed during one): the server clears that away in the background once it runs, and tries
  again if it can't at first. So do steps 3 and 4, wait until neither of these shows anything of the project, then step 1 and the command again:

  ```bash
  ls -d <data-dir>/disk-areas/<id>                            # the mail disk's: <data-dir>/mail/disk-areas/<id>.mail
  sudo dmsetup ls | grep -E ':<id>(\.mail)?[[:space:]]'
  ```
- **A process by its number, or a mount:** somebody works on the disk by hand. End that, and run it again. After "couldn't be stopped" the process
  may be the VM itself, still exiting: wait a few minutes and run it again.
- **Anything else, or it says so again: restart the machine.** That stops the VMs of every project. **First the check of step 3:** every disk it lists must
  be saved, whichever project's it is, unless nobody needs it. The server's unit is still away since step 1, so the server doesn't start by itself.
  `sudo reboot`, run the command again, then steps 3 and 4.

**The replaced disk is kept** as `<data-dir>/disk-restore/<id>/replaced-<time>.img`, and the command says where: it alone has what was written since the
copy. Only the project's deletion removes it, so delete it yourself once nobody needs it.

`owner.json` beside it says which project it is of, not only by its name: if the id is registered again, the server deletes what the former
project left at its next start, and the command never names it. **"No record that can be read of whose it is":** no run leaves a disk
without one, so somebody changed the directory, or the disk is failing. It may be a former tenant's: move the directory away, give it to nobody.

**Mail disks: `--mail`.** With it every form of the command is about the disk of the project's mail server instead of its app's. With
`--replace` it ends the mail server's VM and leaves the app's running, and the other way round without `--mail`. What differs:

- **The copy goes only to the very mailboxes it is of.** One of mailboxes that were deleted, and enabled again since, is refused.
- **`--replace` is refused if the mail server couldn't start on the copy,** because the project may run no mail layer that is here
  (`docs/mail-vm.md`, "The address of the source"). Then give the command the server's `JKBASE_MAIL_SOURCE_TEMPLATE`, `JKBASE_MAIL_UNPUBLISHED_SOURCE` and `JKBASE_MAIL_SOURCE_ON_REQUEST`.
- **Its mail server doesn't start afterwards,** by anything, until the steps after a restore are done: letters that the copy still holds may
  have been sent long ago and would go out again (`docs/managed-mailboxes-design.md` §7). The server does them by itself once it runs, and
  no option skips them. Mail that arrives waits. See "After a mail disk was put back" below. Deleting the mailboxes works as ever.
- **Replaced disks are kept** as `disk-restore/<id>/mail-replaced-<mailboxes' id>-<time>.img`, and so is the copy an upgrade had made, with
  `-upgrade` in its name. They count in the project's storage and are listed by `jkbase mail admin planes`. All mail that came since the copy is
  only there. **They may put the project over its storage quota, and none can be given up before the restore is through.** Over it, deploys that
  grow and new objects are refused. The command says so with the numbers; `jkbase quota --project <id> --set-storage-gib <GiB>`, with the
  operator's token, raises the quota until then. Once nobody needs one, and the restore is through: `jkbase mail admin give-up-disk <project> <disk>` deletes it for good. The rest go when the
  project's mailboxes or the project are deleted.
- **An upgrade of the mail server that never ended is over:** its record goes, and the layers from before it come back.
- **If it stops halfway, the mail server may not start,** not even on the disk from before, until the command is run again to its end: the list
  without `--project` says `CUT SHORT`. This is so that the disk from before never passes for the copy. If no copy is to be had,
  `restore-disk --mail --project <id> --give-up` lets the disk from before serve on. It is refused if there was none, or it was in the middle of an
  upgrade or of an earlier restore, or if the disk isn't surely the very file that was here when the restore began.
- **After the data directory was copied to another disk or machine while a restore was outstanding,** nobody can tell whether a mail disk is the
  copy or the one from before, so it stays down and `--give-up` refuses. Put the copy back once more with `--newest --replace`: the disk that
  is here is kept.
- **`DAMAGED`** in the list is a file beside the disk that can't be understood. The mark: put a copy back with `--replace`. Only the record of the
  last restore, `data-disks/<id>.mail.restored`: the message says so. If the store says that no restore is outstanding, stop the server and move
  that file away; the disk then starts as any other. If it says that one is, follow the message: moving the file away has all steps done again, and on
  a disk that has served since, that cancels letters people wrote.
  What is lost with the record: mailboxes that were deleted before that restore count their 30 days from the deletion again, not from its end.
  The owner file, `data-disks/<id>.mail.mbx`, with another owner or none: nobody can tell whose the disk is. With the server stopped, move all `data-disks/<id>.mail.*` away, keep them, and put a copy back with `--newest`.
- **`--mail --all` passes over one that was cut short or has a damaged file,** names it and fails: only you know whether to replace its disk. It also
  goes on past a project whose mail disk it can't find out about, names it at the end and fails.

**After a mail disk was put back.** Start the server. Then, for each project:

1. `jkbase mail admin restored <project>` says whether it is through, since when it fails and why, which waiting letters were cancelled and which
   mailboxes were made again. `jkbase mail admin planes` has the state of all. With few letters it takes minutes; a try may take three hours.
2. Once it says "Open again since": a mail app signs in and shows mail from before the copy; a letter to one of the mailboxes arrives; what waited
   on the server since the loss arrives too (`jkbase mail mailbox held list`).
3. Tell the owner to run `jkbase mail mailboxes restored`. **Each cancelled letter may or may not have been sent before:** its writer has to look. Mail
   between the copy and the loss is gone, except on a replaced disk. Mailboxes made again are empty, and devices whose app password is newer than
   the copy need a new one.

**If it doesn't end:**

- It fails, and `restored` says why. The server tries again by itself, with growing pauses; the log has each try. Remove the cause it names: no
  room or memory, a base image without this version's agent (install it), a mailbox row that can't be read.
- A restart of the server is safe at any moment: the steps begin anew.
- The copy itself is the cause (its mail server doesn't start, or its answers are refused each time): put an older one back.
  **First save what `jkbase mail admin restored <project>` prints:** the new restore begins its lists anew, and a letter cancelled now that the older
  copy doesn't have is named nowhere else. Then, with the server stopped as for an app's disk above: `restore-disk --mail --project <id> --record <name> --replace`. The disk that is here is kept.
- Only its queue is (the reason names letters or the queue, and mail matters more than what waits there): `jkbase mail admin drop-restored-queue <project>`.
  **It deletes every letter still waiting in that queue, also those between the project's own mailboxes, for good.** It is refused before a try has failed and
  after the end; it is on record with your account and the time, and the owner sees that it was done, and when.
- Nothing opens the mailboxes without the steps. Don't move or edit the files beside the disk to get there: the old letters would go out.

**Not covered:** a copy written by a newer mail server than the installed one isn't detected. After going back to an older layer, check when it was
installed against the time of the copy, and take a copy from before the newer one. And the list of letters is what the project's own mail server told.

Without `--mail` the command is about the apps' disks alone. Nothing about mail stops it or changes its exit code. When it is done, it names the mail
disks that are still missing or don't start, and the projects of which that couldn't be found out.

**If it stops halfway:** run the same command again, without `--replace`; if it then says that a disk is here, that is the one from before:
add `--replace`. The disk's name leads to a whole disk at every moment, the old or the copy. While it fetches, the opened copy is
in `<data-dir>/disk-restore/.restore`, a tenant's whole disk. Every run deletes that first, also one that only lists; if you won't run it
again, delete it yourself.

## Databases

`jkbase db restore` reads only backups on the server's own disk. `jkbase-server restore-db` puts an off-host copy there,
checked against its hashes. It never opens it and never touches a database, so it replaces and deletes nothing and
asks no question. The server must be stopped, also to list the copies: the command takes the control store's lock.

```bash
jkbase-server restore-db --backup-config <file>                                  # projects that lost a database
jkbase-server restore-db --backup-config <file> --all                            # the newest copy of each, but see "Disks"
jkbase-server restore-db --backup-config <file> --project <id>                   # one project's copies
jkbase-server restore-db --backup-config <file> --project <id> --newest
jkbase-server restore-db --backup-config <file> --project <id> --record <name>   # that one
```

- **`--newest` and `--all` pass over** copies that a check found BAD or that are dated in the future, and say so if a newer
  one was. `--record` takes a BAD one only with `--accept-bad`: it is still refused if it isn't whole.
- **"There are copies of 2 databases":** the project lost more than one (as after losing a second server), or has a new one with
  copies of its own; the newest copy may be of an empty one, and nothing recorded says whether the older was ever restored into it. The
  message has the command for the newest copy of each, with its date and size: choose one and run it.
- **"Use the recovery key":** copies made before the catalogue recorded their file, and those of a deleted project,
  open only with it. Add `--recovery-key-file <file or ->`. A deleted project's copy goes only to a project of the same
  name **and owner**, only by `--record`.
- **Room:** the copy's size, once more for its sealed form, and 1 GiB to spare, where the data directory is.
- **The backup waits.** The new database's nightly backups don't push it out, it takes none of the project's 45 places,
  and no quota counts it. Once restored, it is kept as long as a backup taken that day. If nobody wants it, delete it:
  `jkbase-server restore-db --backup-config <file> --project <id> --discard <backup-id>`.
- **If an owner can't be reached,** you can't restore it for them, and nothing needs doing for the backup to wait. But about 30
  days after the copy was uploaded the provider may have none left, and **a placed backup is never sent off-host again**: this disk may then
  hold the only one. Keep a second copy of `<data-dir>/db-backups/<project>/<backup-id>.tar` on another machine, encrypted, since it is the
  tenant's whole database, until they have restored it. If the file here is lost, put that one back under the same name before
  they restore it. `db backups` lists the backup as `damaged` meanwhile (if other backups of the project are there), and as good again
  within an hour or so of the file's return; a large one, or one of many, takes longer to read.
- **If the log says that a project's backups "are not where they were stored",** its folder in `<data-dir>/db-backups`, or all of
  them, is missing or empty: a disk that isn't mounted, or a folder that was moved. Nothing is marked damaged for that, though no backup of
  it can be restored until the files are back under the same names.
- **If a backup's own file is damaged** ("a managed-db backup is damaged" in the server's log), its owner restores another one. An
  off-host copy of it, if the catalogue has one, comes back with `restore-db --project <id> --record <name>`, as a backup of its own. If it is a
  placed one that is damaged, move its file away first.
- **Don't drop the new database or delete the project while the lost one's copies matter.** `jkbase db drop` and deleting the
  project mark every copy of the project's databases for removal, the lost one's too. Dropping leaves a backup that is
  already placed; deleting the project removes that as well.
- **If `restore-control --replace` is run again afterwards,** run `restore-db` again too: the new control store doesn't
  know the backups. Their files are still there and are used again, not fetched. That works only for a copy which the new control
  store lists: take one uploaded after the databases' copies. A file it doesn't list stays on the disk until the
  project is deleted, and no command takes it.
- **If it stops halfway:** run the same command again. Nothing counts as a backup until all of it is in place. If it
  says that one is here but not finished, it waits for that next run, and the server doesn't delete it; the owner can't
  restore it until then. If nobody wants it, `--discard` or deleting the project removes it. While it fetches, the
  opened copy is in `<data-dir>/db-backups/.restore`: a tenant's whole database. Every run deletes that first, also one that only lists;
  if you won't run it again, delete it yourself.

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
- **`restore-disk`, `restore-db` and `restore-files`** each say how they stand: "Disks", "Databases" and `docs/restore-files.md`.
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
`jkbase.redb.replaced-<time>-<n>`, and the report says where. The report also names those that earlier runs kept: if a run
was cut off, the server's own store is one of these. They hold secrets: delete them when you no longer need them.
If files were set aside, keep all of them as long as those: one may have the only keys to what they have in the slow tier.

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

**Not if you used `--set-all-aside` because the copy lacks a project's data key** (above). The command doesn't refuse
then, but what that project's object store has in the slow tier can't be read: only the store that is kept has the key.
