# Backups off the server

Where the operator has turned them on, the server sends encrypted copies of what a project stores to
another provider. `jkbase backup` tells you, as the project's owner, how that stands:

```bash
jkbase backup                 # last copies and what they lack, what waits and why, the limit used
jkbase backup --files         # the files not sent yet as they are now, a page at a time
jkbase backup --json          # the server's answer as JSON (also with --files)
```

- **It covers your object store, your managed database and your mailboxes.** Servers' data disks are not
  copied off the server unless you turn that on. Mailboxes are copied once a day, always and at no charge:
  if the server's disk is lost, so is all mail since the last copy, normally up to a day's. It says when that copy was made and what
  would be lost now: more if the copies are late or off, everything before the first. Apart from that it says
  which copy was checked and what was read in it. A copy not checked yet may turn out to be unreadable. **Mailboxes with more than
  about 27 GB in use on their disk aren't copied:** the server can't read more in the time a copy has. It then says TOO BIG, and an earlier copy is kept.
  Slow-tier files are off it already, but kept in that one place only.
- **It says OFF when the server sends no backups.** `jkbase db backup` is separate: those copies stay
  on the server.
- **There is a limit, for all your projects together.** Copies of files you overwrite or delete count
  until they expire. When the next file doesn't fit, it and those after it wait until older copies expire.
- **A file the server can't read from its own disk as it was stored is said to be so,** and holds up no other. No backup
  has it as it is now. The server keeps trying; uploading the file again replaces it.
- **A file is backed up once it was sent and a later copy names it.** A restore brings your files
  back as the last good copy has them. `jkbase backup` says whether that is how they are now.
