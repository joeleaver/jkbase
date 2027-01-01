# Mail VMs: running them

For the operator. The design is [managed-mailboxes-design.md](managed-mailboxes-design.md) §3, the mail layer
[mail-layer.md](mail-layer.md), the ports clients use [mailbox-client-ports.md](mailbox-client-ports.md).

**Off until you give them memory.** With `JKBASE_MAIL_VM_BUDGET_MIB` at 0 and no project that has mailboxes, the server
offers none, starts no mail VM, and makes nothing for them at the mail provider. Once there are any, setting it back to 0 only
stops new ones. With memory, a project's VM starts when its mailboxes are switched on, before it has any mailbox. Until the
platform has its first mailbox only an operator can switch them on. (The hosted platform has mailboxes since 2026-12-29.)

## What must be there before the first one

| What | How |
|---|---|
| The jailer of the same Firecracker release, beside its binary | `<fc-dir>/release-v1.15.1-x86_64/jailer-v1.15.1-x86_64`, by `tools/fetch-firecracker.sh`; builds use it too |
| cgroup v2 with `cpu`, `memory` and `pids` handed down from the root | `cat /sys/fs/cgroup/cgroup.subtree_control`. The jailer makes `/sys/fs/cgroup/jkbase-mail` itself |
| uids and gids 200002 to 200254 used by nobody | Slot address `172.16.0.N` runs as 200000 + N. Look in `/etc/passwd`, `/etc/subuid`, `/etc/subgid` |
| `iptables` with the `mangle` table and conntrack, `ebtables` with `nat`, `ebtables-save` | The fence is made with them, and no VM starts without it |
| Kernel, rootfs and layers that only their owner can write and every user can read (root's own are made readable at the start), on the filesystem of `<data-dir>` | They are hard-linked into the jail. A start names the file that isn't |
| The mail layer in the store | `tools/ship-stalwart-layer.sh <host>`; `runtimes.stalwart` in `<data-dir>/baselayers/platform.json` |
| `JKBASE_MAIL_SOURCE_TEMPLATE`, or `JKBASE_MAIL_SOURCE_ON_REQUEST` or `JKBASE_MAIL_UNPUBLISHED_SOURCE`, and `JKBASE_MAIL_SOURCE_URL` | Where users get the source of the mail server that runs, [below](#the-address-of-the-source). Without the right one no VM starts |
| `--smtp-hostname` on the mail edge | Without it the edge takes no mail from outside, for mailboxes either. **The server doesn't check it:** the edge says what its build can do, not how it is set up. Steps 3 and 6 of the [activation runbook](mail-activation-runbook.md) |
| `JKBASE_MAIL_VM_BUDGET_MIB` | Memory for all of them together, 640 for each. 0, the default, lets no project have mailboxes |

## The address of the source

Users are owed the source of the very version their mail server runs (AGPL §13). Every connection is told where it is.

| Setting | Value | For |
|---|---|---|
| `JKBASE_MAIL_SOURCE_TEMPLATE` | `https://github.com/joeleaver/jkbase-mail-server/releases/tag/{tag}` | Layers whose source is published |
| `JKBASE_MAIL_SOURCE_ON_REQUEST` | `https://github.com/joeleaver/jkbase/blob/main/docs/mail-source.md` | Every project approved for mail, while its layer's source isn't published: the page says how a user asks for it |
| `JKBASE_MAIL_UNPUBLISHED_SOURCE` | `<project>=https://github.com/joeleaver/jkbase/blob/main/docs/mail-source.md` | The same for one project alone, the operator's own (here `www`) |
| `JKBASE_MAIL_SOURCE_URL` | A plain address without `{tag}`: `https://github.com/joeleaver/jkbase/blob/main/docs/mail-source.md` until the source is published, then `https://github.com/joeleaver/jkbase-mail-server/releases` | Going back to a server from before the others |

- **The server fills in `{tag}` for each VM from the layer that VM has**, so while an upgrade is under way, and VMs of two layers run
  side by side, each names its own source. A template without `{tag}`, or that isn't plain `https`, starts no new VM on a
  published layer, and the server says so in its log when it starts.
- `ship-stalwart-layer.sh` leaves a record beside each layer, `<data-dir>/baselayers/sha256-<hash>.source.json`: version,
  commit, the archive's SHA-256, and whether it is `published`. It is found by the layer's hash, so it can't be another's. No record counts as not published.
- **A layer whose source isn't published starts only on an offer to give it on request.** With neither setting, the default,
  mailboxes on it fail with "the source of this mail layer isn't published yet". Each such start is in the log.
  - `JKBASE_MAIL_SOURCE_ON_REQUEST` makes the offer to every project. **It lets nobody in:** which projects get mailboxes is
    still the operator's approval for mail, asked when they are switched on and at each start of a VM. Approval for app mail is
    the same approval. Whoever sets it owes the source to any mailbox user who asks, so keep the archive of every layer that
    runs ([mail-layer.md](mail-layer.md)).
  - `JKBASE_MAIL_UNPUBLISHED_SOURCE` makes it to one project alone, and is that project's address if both are set. Take it away
    before that project is deleted: its name could become somebody else's.
- **The mailbox setup page** (`/mail/setup`) is one for all projects, so it names `JKBASE_MAIL_SOURCE_ON_REQUEST`, or without it
  `JKBASE_MAIL_SOURCE_URL`.
- **A mailbox that had begun is never stopped over any of this**, also when its VM has to boot again: while the settings give no
  right address, it keeps the one it has, with an error in the log. Its address is looked at when the server starts; if it is another, the VM
  restarts once, cold, with the same layer and mail. An upgrade needs the right address for the new
  layer, and is refused without it.
- **A restored mailbox gets the newest layer its project may run:** the store's, or else the one its VM had. `restore-disk --mail --replace`
  refuses, and leaves the disk that is there, if it may run neither. It reads the same settings from its environment.
- **Before going back to an older server, `JKBASE_MAIL_SOURCE_URL` must be set,** and plain. Older servers know only that one: they
  give it to every mail VM as it is, and restart each once for it; without it, or with `{tag}` in it, no mail VM boots. This server gives
  it to no mail VM, only to the setup page if there is no offer to all, and says in its log when it starts if it is missing or not plain. An older server doesn't know the exception either: it starts
  any project's mailboxes on the layer in the store.
- **Going back to a server that knows the exception but not `JKBASE_MAIL_SOURCE_ON_REQUEST`** (bbf6c43d is one) stops no
  mailbox: it ignores the setting, and a VM that had begun keeps its address and starts again. Until you go forward again it refuses what is new
  on an unpublished layer for projects other than the one in `JKBASE_MAIL_UNPUBLISHED_SOURCE`: first starts, upgrades to such a
  layer, and restores of a mailbox whose VM's image is gone. So leave that setting and `JKBASE_MAIL_SOURCE_URL` as they are.

**When the source is published:** ship the same layer again, without the exception, which puts its record right; set
`JKBASE_MAIL_SOURCE_TEMPLATE`, and `JKBASE_MAIL_SOURCE_URL` to the releases; restart the server; look at the greeting; take `JKBASE_MAIL_UNPUBLISHED_SOURCE` and `JKBASE_MAIL_SOURCE_ON_REQUEST` away. An older layer that a VM still runs
needs its record put right too: ship it from a store that has it, then the newest again, or upgrade that VM first.

## The first mailbox

**It can't be undone.** With it the store needs `mailboxes`, and no build of the server or the mail edge without them starts
on this machine again ([start-check.md](start-check.md)). So it takes the operator's token. The project it
is to be in has mail approved and a verified mail domain; if it isn't yours, add `--project` ([below](#setting-mail-up-for-a-customer)).
Until there is a first mailbox, switching a project's mailboxes on takes the token too; a customer gets a 403. In this order:

```bash
jkbase mail mailboxes enable --as-operator             # with JKBASE_ADMIN_TOKEN set
jkbase mail mailboxes status                           # until it is on
jkbase mail mailbox add jo@example.com --as-operator   # the step that can't be undone
```

Which project: the one its website and domain are in. Mail doesn't need a project of its own, as it can be switched off and deleted
by itself ([below](#switching-off-and-deleting)). Neither takes the needs back.

Before it: the check before each start is installed, and the server **and the edge** that run are builds with mailboxes. The
server asks the edge itself (`JKBASE_MAIL_EDGE_ADDR`). If that one can't do them or doesn't answer, nothing is made and nothing
is needed. It asks twice, at once and right before it writes. **Don't restart or replace the edge until the command has answered:**
one that came after the last question isn't seen. The log then says `FIRST MAILBOX`. From there on projects with mail approved
switch mailboxes on and make their own.

Everything before that step can be taken back, with one limit: a project that has switched mailboxes on may have a row
that builds from before 2026-12-25 can't read.

## Setting mail up for a customer

The full order, DNS included, is in [operating mail](operating-mail.md#setting-up-a-customers-mail). With the operator's token (`JKBASE_ADMIN_TOKEN`), signed in as anybody, these work on a project of another owner. What they make is
the owner's, and counts against the owner's limits:

```bash
jkbase mail approval approve <project>
jkbase mail domain add example.com --project <project> --as-operator      # shows the DNS records; also list, verify
jkbase mail outbound request --project <project> --as-operator --note "…" # also status
jkbase mail outbound approve <project>
jkbase mail mailboxes enable --project <project> --as-operator            # also status
jkbase mail mailbox add jo@example.com --project <project> --as-operator  # also list, set (quota, aliases)
```

The domain must be a verified custom domain of the project first (`jkbase domain add`, `verify`): that is the owner's to do, and so
are the owner's other mail commands. App passwords, invites, export, held mail, mail keys, the send log, switching off and deleting
answer an operator as if the project weren't there; suspending answers `403`. So the customer makes their own password.

The server's log has a line `operator, for the owner: …` for each such call, with the project, its owner and who was signed in. In
the owner's `mailbox log`, switching on and each change of a mailbox are by `operator`; domains and the request to send aren't in it.

## Where things are

Under `<data-dir>/mail/`, where no version from before mailboxes looks:

| Path | What |
|---|---|
| `data-disks/<project>.mail.img` | The mail. Never mounted or read by the host |
| `data-disks/<project>.mail.mbx` | Whose it is: the `mbx_id`. A disk without one, or with another's, is neither booted nor deleted |
| `content-images/<project>.mail.ext4` | The VM's facts, the management secret among them, and its layers. root only |
| `snapshots/<project>.mail/` | Its memory while it sleeps |
| `run/<project>.mail/` | `console.log`, and what the next server needs to take the VM over |
| `jail/<firecracker>/<project>/` | Its chroot, only while it runs |

Its cgroup is `/sys/fs/cgroup/jkbase-mail/<project>`: 640 MiB without swap, one CPU, 32 processes.

`/run/jkbase-mail-slots/<N>` marks slot N (address `172.16.0.N`) as one that a mail VM had, until its fence is proven
gone. While a mark is there and the host's rules can't be listed, no other VM starts in that slot.

## The fence

Every 30 seconds the rules of each running mail VM are read back: `JKMAILFW` and `JKMAILFWD` in `iptables`' `mangle`,
`JKMAIL_L2` in `ebtables`' `nat`. By them its TAP passes only its own MAC and address, by ARP or by TCP to the host, and
nothing that didn't come by the bridge. What is missing is put back, and a rule in these chains that jkbase didn't make
is removed: add none. If that fails the VM's TAP is taken down until it succeeds. The TAP also goes when a mail VM can't be
proven dead, or when the jails can't be listed at a server's start.

## States

`GET /admin/mail/planes` shows each project's, with the reason of a failure; `GET /admin/mail/budget` the memory.

| State | Its VM |
|---|---|
| `starting` | Being made, or started cold for a larger disk, for other facts or because it died. Clients hear "try again later" |
| `on` | Runs, or sleeps and is woken by a client |
| `failed` | Stopped. Tried again after 30 s, then twice as long each time, up to an hour; at once after a server restart. Keeps disk and memory |
| `off`, `revoked` | Stopped. The memory is given back once it is proven dead; the disk stays. Tried until it is: after 15 s, then twice as long each time, up to 4 minutes |
| deleted (the mail alone, or the project) | VM, disk and all files go. Until they have, the project's next mailboxes wait. Tried as often |

`off` is the project admin's doing, `revoked` an operator's. Neither ends by an approval: the project's admin runs `mailboxes enable`.

One that runs is asked every 5 seconds whether it is well. If its Firecracker is gone, or it hasn't answered 12 times in a
row, it is started again from cold: the first time at once, then after 30 s, and twice as long each time it dies again. Ten
minutes of good health after the pause make it a first time again.

One whose TAP is down, because its fence couldn't be proven, can't answer and is left running: a new one would need the
same fence. It goes on as soon as the fence is whole.

A stop kills the VM and waits up to 30 seconds for the proof that it is dead. Other projects' wakes and deploys go on
meanwhile; this VM neither starts nor wakes until the proof is there.

As long as a mail VM runs, the server has its disk's loop device open too, so that nothing the VM does can free the
device's number for another disk. Once the VM is dead the server writes the disk out and closes it, before anything is let
go. That may take as long as the storage does, and is waited for as the proof is: 30 seconds, then asked again.

A project over its monthly bandwidth cap has its mail VM put to sleep with the rest and its client sessions cut. No
client wakes it until the month turns or the cap is raised. One that is `starting` stays so till then.

An existing VM keeps its layer. A new one in the store is for new VMs only.

## Switching off and deleting

By the project's admin, not the operator; design §8.7 says what each keeps.

```bash
jkbase mail mailboxes disable                    # deletes nothing; `enable` brings everything back
jkbase mail mailboxes delete                     # only while off: ALL mail of the project, for good
jkbase project delete <name> --delete-mailboxes  # the project and its mail; without the flag it asks
```

While a project's mailboxes are off, mail to them gets `451`. On again needs 640 MiB free in the budget. After `delete` the mail
disk goes within a round of the keeper, and the log says `mailboxes and their mail deleted by their owner` with the project and `mbx_id`. The nightly copies made
so far are kept about 30 days more. **Neither takes back a need**: `mailboxes` and `platform-mail-domain` stay on the list, so an older build
still doesn't start here ([start-check.md](start-check.md)).

## Its accounts

The mailboxes in the control store are the truth. A loop of its own (`mail_vm/reconcile.rs`, with the calls in
`jkbase-mail-admin`) brings the accounts of each VM that is `on` and runs into line: within seconds of a change or a start,
and every 5 minutes for whatever changed inside. Until then the API says `pending`. It wakes a VM only for a
way in that was taken away (below); any other that sleeps is looked at when it runs again. If a run doesn't get everything done, the next is after 30 s, then twice as long each time, up
to 10 minutes, and at once after another change.

**Who loses a way in** (an app password revoked, a mailbox suspended or deleted) is out at once, whatever the VM does: the change
shuts the project's client ports in the same write, and they say "try again later" to everybody until the VM is known to have it.
The order is always the store, the VM, the sessions cut, the ports open. Usually that is a few seconds. It is as long as the VM
can't be told, so a project whose mail programs all fail while its plane is `on` has a VM that hangs or doesn't start: see the
log. While the ports are shut, a VM that runs is told again 30 s after each run that failed, without longer pauses, so one that hung
and is well again opens within about a minute. A VM that sleeps is woken for it, at first at once, then after 30 s, and twice as long each time, up to 10 minutes. After a
start from cold the same holds for everything that was ever taken away, since the VM's disk may have lost the last of it.

**A setup link** is shown to the project's owner while it is open, with its two times and never its secret, and can be
cancelled. If somebody uses it at that moment, one of the two wins; if they did and got no password after all, it stays
cancelled.

**An app password** is made by the VM, listed in the store, and only then shown, once. The host has its tag, name and state, never
the password or a hash of it. If anything fails in between, whoever asked gets nothing, and the VM's is destroyed at once or by the
next run: a VM keeps none that the store doesn't list. The store says `lost` of one that the VM no longer has: make a new one.

**An account is destroyed only while it carries, itself, the very deletion of its own mailbox that the host says is over.** Each
deletion has a number (its time, always higher than the last). The VM's account keeps the highest it heard of in its description
(`jkbase mb-… deleted <n>`), and an undelete makes that `undeleted <n>`, never nothing: so a control store put back from an older
copy can't delete again what came back since. The host asks the account right before it destroys it. The rule and its reasons:
`jkbase-mail-admin/src/mark.rs`. What it can't cover: an undelete that the lost store had and the VM never heard of.

The log names a trouble of a run once, not at each run, after `mail accounts:`

| It says | Then |
|---|---|
| `had an account, and it was gone: made again, empty` | The VM lost a mailbox it had confirmed, mail and all. Look at the disk and the last crash |
| `accounts of no known mailbox` | The VM has accounts that the store doesn't know, as after a restore of the control store. Their sign-in is taken away and **their mail stays**, for you to judge. One that was purged goes only if it carries that deletion: not from a VM disk older than it |
| `deleted, but its account knows better` | The account knows that this deletion was undone, or of a later one: the store is older than the VM, as after a restore of the control store. Or its description was changed. Its sign-in is taken away, and its mail stays even when its time is up. Undelete the mailbox before that, and delete it again if it should go. After that it can't be undeleted, and its address stays taken: there is no command for it yet |
| `its account doesn't carry this deletion` | Its time is up, but the VM didn't take the mark, so nothing was destroyed. It is tried again |
| `isn't as it should be` | The VM refuses this one mailbox; the others work |
| `no app password made` | The VM didn't wake within 60 s or didn't answer, or a run held its accounts for over 20 s. Nothing was made that works |
| `mail VM not woken; its client ports stay shut` | Someone lost a way in and the VM can't be told. The reason is beside it |
| `mail server call …` | No answer, or none that makes sense: the VM is slow, hangs or is on its way down. Whether it starts again is decided above, not here |

## Mail on its way in

`jkbase-mail-admin/src/lmtp.rs` is how the server hands one letter to one
mailbox. Only a `250` to the whole letter counts as stored; every other end says at which step it came, as that decides who has to
wait (design §5.4). The program says `250` for a full mailbox too and keeps the letter in its queue, so the host has to know the room itself.

## A mailbox on its way out

`jkbase mail mailbox export <address> --bucket <bucket>` puts a mailbox's letters, calendars and contacts into a bucket
of the project's own, as `mailbox-exports/<address>/<time>-<id>.tar`, and `jkbase mail mailbox export <address>` tells
how it goes. Whoever may make the mailbox's passwords may export it. The job is `jkbase-server/src/mail_vm/export.rs`;
`jkbase-mail-admin/src/export/` reads the mailbox into a tar, streamed.

- It signs in as the mailbox, with a password of its own that ends after an hour, works from the host's address only and
  can change nothing in the mailbox, and no password. The mailbox role has the same rights to read, or the password
  couldn't; an ordinary app password doesn't get those for JMAP.
- `mail/<number>-<folder>/<number>.eml` is a letter, byte for byte. A letter in several folders is there once, under the
  first of them. `flags/*.json` names each letter's folders, flags and date; `folders.json` has the folders' true names.
- `calendars/<number>-<calendar>/<number>.ics` is an event with all its repetitions, or a task, and
  `contacts/<number>-<address book>/<number>.vcf` a contact, as the program gives them to any CalDAV or CardDAV client.
  `calendars.json` and `contacts.json` have the true names of the calendars and address books. Only the mailbox's own
  are in it: what others share with it, or it only subscribes to, is left out.
- **`complete.json` comes last, with the counts. An archive without it is broken off.** A letter that was listed and
  couldn't be read is tried again, and if it still can't be after 5 listings the export fails and says so. Letters that
  come or go meanwhile may be in it or not, and one whose conversation was joined with another may be in it twice. The
  same goes for events and contacts: they are listed until a listing brings nothing new, and one that is moved meanwhile
  may be in it twice.
- Limits: an hour, 80 GB, a million letters, events and contacts together, 1000 each of folders, calendars and address
  books, 48 MiB a letter, 30 s without a byte. Over one, the export fails and says so.
- The mail server has 64 MiB for what is being read, `maxBufferedMemory`, and answers 503 when large letters take it all. The
  export then asks for the same thing again each second for 2 minutes, and fails after that.
- **The object is there only once the archive is whole.** Until then it is an unfinished upload, which counts against
  the project's storage quota like any other. However else the export ends, the upload is dropped.
- It ends within seconds, and says why, when the mailbox is suspended or deleted, the VM is upgraded, sleeps, starts
  again or is deleted, or the project's approval is taken away. It holds nothing that these wait for. While it runs the
  VM doesn't count as idle.
- One runs at a time on the host. A mailbox has one at a time, and a project has one waiting.
- The reconciler leaves the password of a running export alone, and removes it in the next round after its end; after a
  restart of the server it removes it as one that the store doesn't list.
- A restart of the server ends an export as failed, unless its object was already complete. It has to be started again.
  While the project's object store can't tell which it is, the export stays as it is and the server asks again every minute.
- Then the mailbox gets a letter that says when it was exported. While the VM isn't up that is tried three times; the
  state says if it didn't arrive.

In the log: `an export failed`, with the reason the customer was given, and before it what the operator needs to know
beyond that.

## Letters and search

A letter can be found by its words some time after it is stored: the mail server puts it into its search index in the
background, in steps that keep to the VM's memory. 400 letters of 1 MiB of ordinary text take half a minute, and as many
of nothing but random characters over two minutes. What isn't indexed yet when the VM ends is indexed after its next
start. A letter has at most 1 MiB in the index: of one with very much text, the words that come
after that aren't found.

## Large letters at the same time

A letter that a mail program is storing is written to the data disk while it comes in, to a file without a name, so a
connection takes little memory however large the letter is. It may come in as slowly as it likes: nobody waits for it.
When the connection or the mail server ends, the file is gone.

- **To be stored, a letter has to be in memory.** The commands of one mailbox take turns, and of those whose turn it is
  one is stored at a time, or two of up to 1 MiB. So a mailbox waits for one command of each other mailbox at most.
- **What is coming in counts against its own mailbox's quota**, as if it were stored. Over it the answer is
  `NO [OVERQUOTA]`. Mail from outside may take that room meanwhile: each file is held against the quota once a minute,
  and deleted if there is none left, whatever its connection is doing.
- `NO [UNAVAILABLE]` means that the file couldn't be written: look at the data disk.
- A command may have 64 KiB beside its letters. For `APPEND` that is some 300 letters in one command; beyond it the
  answer is `BAD [TOOBIG]`.
- `BYE Can't tell where this command ends`: an `APPEND` was written wrong, and what follows it may be a letter's text.

Letters that are read wait in the same line:

- A letter is in memory only in a turn. While nobody else waits, the turn goes on as long as the client reads. Once
  somebody does, it ends after 0.2 s, or after 0.05 s in which the client took nothing, and the connection keeps 32 KiB
  until its client has read them. Then it lines up again. So a slow client gets every letter whole, only later.
- **All that waits for clients has 48 MiB together.** Beyond that the mailbox with the most waiting loses the connection
  with the most.
- A letter may be deleted by another program while a client reads it. A client that reads on at once mostly gets it
  whole. If the letter has to line up again after the server has taken it off its lists, soon after the deletion, the
  connection is closed in the middle of it. What was sent until then is right, and it is never said to be complete.
  Moving, copying or flagging a letter doesn't do this.
- Calendars and contacts are made in turns too. Beyond 16 MiB in one answer, the rest of the events or contacts is
  listed with a 507, to be asked for again. While other mailboxes have answers waiting, an answer is made no larger than
  this mailbox's share of the 48 MiB. So a slow client whose large answer was cut gets a smaller one when it asks again,
  and the rest after that.
- What one of these requests takes in memory is counted, all of it: what it says, what it looks at and its answer. A
  `PROPFIND` or a `REPORT` may take 96 MiB and is made alone; others may take 48 MiB, two at a time. Beyond that, or for
  an answer over 24 MiB, the client gets a 507 and the log says `limit.memory-budget`. A body over 1 MiB gets a 413,
  whatever it asks for.
- A request may name 1024 properties, and 512 parts of events or contacts. Beyond that it gets a 403 that says so.
- A large calendar or address book is deleted, copied and moved in steps, and those done when one fails stay done. A
  move that was interrupted may leave a collection named `<name>.moved-<id>`. By then all of it is at the destination,
  except what was changed meanwhile, which stays where it was.

What a mailbox sends that isn't stored as it is comes in to a nameless file too, beyond 32 KiB: a letter over submission,
and the body of a request about calendars or contacts, which may have 1 MiB.

- These files count with the mailbox's others, but up to 32 MiB of them are let through if the quota is used up. Beyond
  that the answer is `452`, or a 507.
- To be queued, a letter waits for a turn. So does a letter of more than 1 MiB when it is delivered to mailboxes here, and
  only one of these at a time is on its way out. Mail from outside has memory of its own to come in, which submissions
  don't take from.

## When one fails

1. The reason in `/admin/mail/planes`, then the log: `journalctl -u jkbase | grep -i 'mail'`.
2. `run/<project>.mail/console.log`: the guest's own words.

| It says | Then |
|---|---|
| `no mail layer in the layer store` | Ship one |
| `not enough room on the host` | A new disk needs its full size, beside what every other disk was promised and 10 GiB. One that can't grow goes on at its size |
| `the mail disk of … is of …`, `files of another mail VM` | The disk is another plane's, as after a restore of the control store. **Don't delete it before you know whose mail it is.** With the right store it works again by itself |
| `the mail disk of … is missing` | The plane was on once and its disk is gone. It is not replaced by an empty one, whatever its state is now. One that sleeps fails at once; one that runs is left running, as the deleted file it has open is the last of that mail: save it before you stop it |
| `died or doesn't answer` | See `console.log`. If it comes back, the guest or its Firecracker keeps crashing |
| `a deleted mail plane can't be read; none starts` | A damaged record may be of any project's VM. Ends go on, no mail VM starts or wakes |
| `can't be proven dead` | A process in its cgroup survives SIGKILL, usually in disk I/O. Slot and disk stay taken, its TAP is taken down. It is tried again by itself. Look at `cgroup.procs` and its `stack` |
| `is dead, but its disk isn't written out` | The host's storage is slow or hangs: see `dmesg`. Slot and disk stay taken, and it is tried again by itself. With an I/O error in it, or no space left: the last writes are lost, and the VM starts from cold, never from its memory |
| `fence was incomplete; put back` | Somebody changed the host's rules. Find out who |
| `a mail VM's file no mailboxes are known for` | At a start: left alone for you to judge |

**Never** remove a disk or its `.mbx` file by hand while its project has mailboxes.

## Test on a machine of its own

`crates/jkbase-server/src/mail_vm/onbox.rs`: the whole life of a mail VM. Its header has the commands. It
refuses a machine with a jkbase on it. `mail_vm/onbox/access.rs` beside it: app passwords revoked while the VM runs, while
it sleeps, and right before it is killed; `upgrade.rs`: upgrades, forward and back, and how long the copy takes;
`letters.rs`: letters on their way meanwhile; `guesses.rs`: who guesses passwords is refused; `export.rs`: a mailbox read
into a bucket; `export_cut.rs`: exports cut in the middle, one of a mailbox in use, and how long a large one takes;
`memory.rs`: letters full of new words, and a VM that is killed before they are indexed; `uploads.rs`: large
letters at once, a full disk and a VM that dies meanwhile; `off.rs`: mailboxes switched off and on
again, beside the project's website, which answers all the time; `first.rs`: the
first mailbox with the real mail edge, and which builds may start after it; `rehearsal.rs`: the nightly copy, its
check, the disk's loss and the way back (steps 1 to 6), a ruined disk replaced under its running VM (7), and a copy cut short, where the runbook
says stop (8), by `tools/mail-rehearsal.sh`, which builds what it needs. All eight took 26 minutes.
`crates/jkbase-server/src/tap/mail_fence_onbox.rs`: the fence alone. Run them through `tools/onbox-ns.sh`, which gives them a network and mounts of their own, so that the machine's rules stay as they are.
