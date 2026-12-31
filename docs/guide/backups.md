# Backups

Where the operator has turned them on (the hosted platform has), the server sends encrypted copies of your data
to another provider. `jkbase backup` tells you how that stands.

```bash
jkbase backup                 # last good copies, what waits and why, the limit used
jkbase backup --files         # files not sent yet, a page at a time (--after <value> for the next)
jkbase backup --json          # the server's answer as JSON (also with --files)
jkbase db backups             # the database's local backups, which you can restore yourself
```

Add `--project my-app` outside the project's directory.

## What is copied

| What | Off the server | How often | Who restores |
|---|---|---|---|
| [Managed database](databases.md) | yes | nightly, and when you ask | you, from the server's own copies; the operator if the server is lost |
| [Object storage](object-storage.md) | yes | files as they change; a copy nightly (hourly too, where set up) | operator |
| [Mailboxes](mailboxes.md) | yes, always, at no charge | once a day | operator |
| Platform records: projects, domains, secrets, settings | yes | nightly (hourly too, where set up) | operator |
| [App data disk](disks.md) | only if you turn it on (billed) | nightly | operator |
| Static sites, built apps, deployment history | **no** | | you, by deploying again from your source |

So keep your source. After a lost server your projects need to be deployed again.

- **Database.** The server takes backups on its own disk nightly and on `jkbase db backup`; you restore one with
  `jkbase db restore`. Those are then copied off the server as well.
- **Object storage.** A file is safe off the server once it was sent **and** a later copy names it. A restore
  brings the whole store back as the last good copy has it. Files on the slow tier are kept in that one place
  only.
- **Mail.** If the server's disk is lost, so is all mail since the last copy, normally up to a day's. Mailboxes
  with more than about 27 GB in use on their disk aren't copied; `jkbase backup` then says TOO BIG and an earlier
  copy is kept.

A restore by the operator stops the server, so every project on it is unreachable meanwhile. Ask early: see
[restore-control.md](../restore-control.md) and [restore-files.md](../restore-files.md).

## Encryption and retention

Copies are encrypted on the server before they are sent; the storage provider can't read them. The platform
operator holds keys that can.

| Copy | Kept |
|---|---|
| Nightly copy | at least 30 days; the last good one longer, while the thing it copies exists |
| Hourly copy | about 2 days |
| Of a deleted project, or of disk backups you turned off | about 30 days, then gone |
| Database backups on the server | the newest 14 |

## Reading `jkbase backup`

- **OFF** means the server sends nothing anywhere. `jkbase db backup` still works; its backups stay on the
  server, so if the disk is lost, so are they.
- A copy **not checked yet** may turn out to be unreadable. **A NEWER copy was checked and found bad** means the
  last good one is the older one shown.
- **LATE** means no nightly copy finished in the last two days.
- **CAN'T READ**: the server can't read a file from its own disk as it was stored. No backup has it as it is now.
  The server keeps trying; uploading the file again replaces it.
- **CAN'T TELL**: the server can't read its own records about something. The operator is told.
- The last lines say what a restore would bring back right now.

The [console](console.md) shows disk backups on the Storage tab; the rest of this is in the CLI.

## Limits

| | |
|---|---|
| Object-storage copies, all your projects together | twice your storage quota in bytes, twice your object quota in files |
| Copies of files you overwrote or deleted | count until they expire |
| When the next file doesn't fit | it and the ones after it wait until older copies expire or the limit is raised |

The quotas themselves are in [Quotas](quotas.md). Database, mail and disk copies don't count against that limit.

## What isn't there

- No restoring files, mail or disks yourself, and no restoring a single file.
- No download of an off-server copy, no backup schedule of your own, and no e-mail when a backup is late.
