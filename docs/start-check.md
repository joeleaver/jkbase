# The check before each start

Some data is lost under a build from before the feature that wrote it: a server without mailboxes
answers `550` for them, an edge without them drops the copies it holds. So a build that can't do
what this machine's data needs isn't started. Design: [managed-mailboxes-design.md](managed-mailboxes-design.md) §3.1.

- **The list of needs** is in the control store (`store/needs.rs`) and mirrored in `<data-dir>/needs`:
  names, and the services each binds (`server`, `edge`). Every server start writes the file again.
- **A build says what it can do:** `jkbase-server --capabilities`, `jkbase-mail --capabilities`.
- **The check** (`/usr/local/sbin/jkbase-start-check`, from `tools/start-check.sh`) compares them before
  every start of either service, from a drop-in of its own (`05-start-check.conf`). It keeps a copy of
  the last build that passed in `/var/lib/jkbase-start-check/`. No list passes; one that can't be read
  refuses.

Two things have a name today. Until one of them is in the list, every build passes:

- **`mailboxes`** (server and edge), from the first mailbox of the whole platform on. Not from a release, from memory given
  to mail VMs, or from a project that switches mailboxes on. That first mailbox is an operator's to make:
  [mail-vm.md](mail-vm.md#the-first-mailbox).
- **`platform-mail-domain`** (server), from the first grant of the platform's own mail domain on. It stays if that is taken back.

## Install it on a machine

`provision.sh` does it for a new one. On one that exists, once, from the checkout of a release that has it:

```bash
sudo tools/install-start-check.sh
```

It restarts nothing and changes nothing if the running builds wouldn't pass. **It must be there before the first
mailbox can get mail and before the platform's own mail domain is granted.** Deploys don't refresh it, or a
rollback would bring an older one back: run it again when the script changes.

## When it refuses

`journalctl -u jkbase` (or `jkbase-mail`) says which names are missing.

- **During a deploy:** the script puts the last build that passed back in place and stops. Nothing was restarted.
  A deploy script from before the check doesn't: run `sudo jkbase-start-check restore server` at once.
- **At a start:** the build is older than the data. Install a newer one, or `sudo jkbase-start-check restore server`
  (or `edge`) and start the service.
- **"can't be read as a list of needs":** with the server stopped, run `sudo <jkbase-server> write-needs` with any
  build that has the command, then start.
- **Replacing the edge by hand:** `sudo jkbase-start-check judge edge` before its restart; refused, `restore edge`.
- **After `restore-control`:** it writes the restored store's list before the store goes live, so builds that are too
  old for it are refused. Install newer ones. If the restore was cut off and you go on with the old store, the list may
  still ask for both stores' needs: `write-needs`, as above, puts that right.

Don't remove the drop-in to get a start through: that is the mail loss it prevents.

## Add a need

1. A constant in `jkbase-common/src/needs.rs`, naming the services it binds.
2. The PR that makes it *work* adds it to `SERVER_CAPABILITIES` and `EDGE_CAPABILITIES`, not the one with the tables.
3. Before the first row that depends on it: `Store::add_need`. If that fails, don't write the row.
4. **If it binds the edge, first make sure the edge that runs can do it.** Otherwise the need refuses the edge's
   next start, and the copy that was kept can't do it either. `GET /capabilities` on its loopback listener asks the one that
   runs (`api/first_mailbox.rs`); the file in its place may be another build already.
5. It can't be undone, so no customer's call may be what adds it: ask for the operator's token.

Nothing removes a need by itself. Switching a project's mailboxes off, deleting their mail and deleting the project don't
either, also when it was the last with mailboxes: `mailboxes` and `platform-mail-domain` stay.
