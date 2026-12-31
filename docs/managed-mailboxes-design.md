# Managed mailboxes (mail Phase 2): detailed design

Status: **design** (2026-12-24), being built in the order of [§13](#13-order-of-work). Built: PRs 1, 2,
3, 4, 5a, 7 and 8a, none of them switched on. The decisions behind it (MB1–MB6) are in
[managed-mail-design.md §12](managed-mail-design.md#12-phase-2-mailboxes-decisions-settled); this
document says how to build them. Phase 1 (mail into apps, sending through SES) is that document's.

Claims are marked **[M]** measured by running the real binary, **[R]** read in source, or **[A]**
assumed, with the PR that must prove it. "Stalwart" is our fork of 1.3.1. "The VM" is a project's
`.mail` microVM.

## 1. In short

- One small VM per project (512 MiB, 1 vCPU), a third VM role beside the app and `.db`. It has its
  own data disk and its own layer, and an app deploy never touches it. **Mail lives in the project of its website and
  domain**, not in one of its own: it can be switched off and deleted by itself ([§8.7](#87-the-ways-back-out)).
- **The host owns the list of mailboxes; the VM owns their contents.** Recipient checks, quotas and
  the console never need the VM awake, and never believe it.
- The host terminates TLS on 993, 465 and 587 and passes the plain session on with PROXY v2. The
  server name in the TLS handshake picks the project; the host never parses IMAP.
- **Every credential is generated, never chosen**: an app password with a fixed, short permission
  list. There is nothing to guess, so there is no account lockout to abuse.
- **`/jmap` isn't public.** Stalwart's management calls live on it. Clients get IMAP, SMTP, CalDAV
  and CardDAV; the host alone speaks management, through a fixed list of operations.
- The VM can talk to one thing: `172.16.0.1:587`. Not to the internet, not to DNS.
- Outbound is a third SES stream, `personal`: one submission for all recipients, complaints counted
  but suppressing nobody. SES's replaced `Message-ID` is translated back on replies.
- Backups are the nightly whole-disk copy of [disk-backups-design.md](disk-backups-design.md), always
  on for mail. **No customer mailbox exists before a restore of one has been rehearsed.**

## 2. What was measured

Release binary, bare process on a development machine, not in a microVM. The binary's rhypedb pin is
older than the fork's head. PR 4 repeats all of it in the VM.

| Question | Result |
|---|---|
| Start to first answer | 0.05–0.2 s [M] |
| Why a restart took 15 s | Starting, not stopping. Before it opens a listener Stalwart asks DNS for the root's `DNSKEY` (`common/src/config/smtp/resolver.rs:326`), 5 s an attempt; the tests ran without DNS. **It skips this when every resolver is UDP-only** [R], and then starts in 0.05–0.07 s with no DNS at all [M] |
| Clean stop | 1.0 s [M] |
| Memory, idle | 73–80 MiB resident, about 27 of it private; the rest is the binary's own pages [M] |
| 300 IMAP connections in IDLE, 8 accounts | 91 MiB resident, 33 private [M] |
| Under a hard 256 MiB cap, caches lowered (§3.3) | 598 messages of 22 KB in 12 s, then one of 24 MiB: peak 153 MiB, never out of memory [M] |
| CPU while idle | none in 20 s [M] |
| New mail to an IDLE client | 0.19 s after the LMTP `250` [M] |
| `kill -9` under load, 100 messages | none lost after its `250`, no unreadable body [M]. A process kill, **not a power cut** |
| Speed against RocksDB | slower by 1.7× on 1 connection, 2.0× on 4, 3.0× on 16 (medians of 8 paired runs, loaded machine) [M]. **Not like for like:** Stalwart's RocksDB backend doesn't sync its commits (`rocksdb/write.rs:132`) [R]; ours does |

Behaviour that shaped the design, all [M] unless marked:

- With a trusted PROXY source, a listener serves nothing until the header arrives. Login works over
  the plain session behind it.
- LMTP refuses an unknown recipient at `RCPT` (`550 5.1.1`), but accepts for a **full** mailbox:
  `250`, then an internal `451` retried for 3 days. The host must check quota itself.
- A forged `Authentication-Results` is stored as it came. The host must remove it.
- Submission refuses another account's `MAIL FROM`, but not another account's header `From`. Nor does
  it add a missing `Message-ID`.
- IMAP answers three wrong passwords, then closes. The default is 16 connections per account.
- **An app password can create further app passwords**, so a stolen one would survive its own
  revocation. Ours carry a permission list without that right (§4.4).
- **Defaults come back.** Any kind of setting that has no object gets the default ones at the next
  start: with none defined, the built-in limit of 5 connections a second per IP returned and cut the
  host's LMTP off. First boot must create an object of each kind, a disabled one if need be.

## 3. The `.mail` VM

### 3.1 The role

`VmRole` (`jkbase-common/src/vm_role.rs`) gains `Mail`, suffix `.mail`. Today
`split_vm_id` takes any id not ending in `.db` for an app VM, so **the first PR makes every match on
the role exhaustive, with no behaviour change**, and only then adds the variant. The compiler then
lists the places to decide. The ones where copying `.db` would be wrong:

| Place | For `.mail` |
|---|---|
| `deploy.rs` (restarts a dedicated DB VM on deploy) | Never restarted by an app deploy |
| `idle.rs`, `db_admin.rs:165` (keep-warm by project) | Keyed by VM id. A mail client must not keep the app and DB VMs awake, nor they it |
| `boot_reconcile.rs:247` (which layers are in use) | Must read `.mail` metadata too, or it deletes a layer in use |
| `jkbase-common/src/storage.rs:205` `data_disk_images` | A third image, counted in the project's storage quota |
| `api/quota.rs:387`, `metering_loop.rs` | Its memory-hours and bytes roll up to the project |
| `teardown.rs`, `orphan_allocs.rs`, `handoff.rs`, `adoption.rs` | Deleted, reaped, handed over and re-adopted like the others |
| `store/mail_gateway.rs:53` `is_app_vm_id` | Stays false. The mail VM gets its own admission (§6.1) |

A `.mail` project needs no database and no deployed app.

**An older server must not be able to delete mail.** At boot the server removes disks whose project it
doesn't know (`boot_reconcile.rs:39`), and a binary from before the role would read `foo.mail` as an unknown
app. So mail disks, their snapshots and their upgrade copies live under **`<data-dir>/mail/`, a directory no
older binary looks in**. The new sweep there deletes a disk only when the store says its project was deleted,
never because it finds no row.

**Nor may it run at all once it would lose mail.** A server without working mailboxes answers `550` for them and
settles mail already in the spool as failed (`mail/inbound.rs:474`); an edge without them drops a copy on `409`, on a final answer
and after 3 days (`inbound/dispatch.rs`) [R]. Releases can't be told apart by "has the tables", since those come switched off. So:

- **The store holds a list of needs**, each a name and the services it binds: `mailboxes` for server and edge,
  `platform-mail-domain` for the server alone. A need is added before the first
  row that depends on it (the first mailbox that may get a `250`; the grant of §9), and first of all to a plain file,
  `<data-dir>/needs`, which every server start writes again from the store (temporary file, sync, rename). Nothing removes one by itself.
- **The first mailbox is an operator's to make** (`mailbox add --as-operator`), as no older build starts after it. Mail approval doesn't
  say that: projects get it to send app mail. The server first asks the edge **that runs** what it can do (`GET /capabilities` on its
  loopback listener, a `404` to whatever comes through the proxy). Can't, or no answer: no mailbox and no need. It asks again right
  before the write. The need goes in with the mailbox, in one transaction. Until then switching a project's mailboxes on
  (`mailboxes enable --as-operator`) is an operator's too: it takes memory and leaves a row that some older builds can't read.
- **A build names what it can do:** `jkbase-server --capabilities` and `jkbase-mail --capabilities` print names and exit. A name is
  added by the PR that makes the thing *work*, not the one that adds its table.
- **A check compares the two before every start**, as an `ExecStartPre=+` in a systemd drop-in of its own for both services. The `+` matters: the
  edge runs as its own user with `/var/jkbase` out of reach, so without it the edge's check could never read the file. Each service is
  asked only for needs that bind it. No file passes, as on a first install; one that can't be read or parsed refuses, and says how to
  write it again from the store. The check lives on the
  machine, not in the release, so it also stops a rollback done by hand or by an old deploy script, which leaves drop-ins it doesn't
  know alone. A binary from before all this refuses the unknown flag [R: clap], and that counts as "can do nothing". The deploy script
  runs the same check before it stops anything.

A refused start is an outage of the platform, loud and undone by starting a newer build; lost mail is neither. So the check keeps a
copy of the last build that passed. **When it refuses a deploy, the deploy script puts that copy back in the service's path**; the server that is
still running would otherwise be refused at its next crash.

### 3.2 Image and layer

Kernel, base and agent are shared with the other roles. Stalwart is one more dm-verity `erofs` layer,
baked like the rhypedb one (`tools/build-base-layer.sh`, `ship-rhypedb-layer.sh`): the static-as-possible
binary, the spam rules, and the first-boot settings. Built with
`--no-default-features --features rhypedb`; the bake **fails if the `enterprise` feature is on** or the
binary carries an enterprise-only symbol. The layer records the fork commit and the hash of its source
archive (§8.4).

The metadata image pins the layers the VM boots, from the first try of its first boot, so a new layer changes
nothing until the VM is upgraded (§3.6). When its facts change (host name, source address), the host makes a new image
with the same layers and starts the VM cold. Operating it: [mail-vm.md](mail-vm.md).

### 3.3 Settings and first boot

Stalwart's file holds only where its store is. Everything else is objects in the store, set over JMAP
[R]. So first boot is:

1. The agent starts Stalwart in recovery mode, bound to loopback, with a random administrator that
   exists only in that process's environment. Its password is passed as `{PLAIN}<password>`: without
   that, Stalwart takes one that begins as a hash does (`_`, `$`, `{`) for a hash, and refuses it.
2. It applies the settings file from the layer, sets the host's management account to the secret in the
   metadata image, writes `settings version N` and a hash naming that secret, and stops it.
3. It starts it normally, **without** the recovery administrator, which would otherwise be a full
   administrator that skips two-factor [M: Stalwart warns so].

The same runs at any cold boot where the settings version or the secret's hash differs from the store's: after
an upgrade, a way back, or a restore, disk and host may disagree on both. Each step can be repeated:
a crash in the middle starts again from step 1. This took 0.2 s where nothing waited on the network [M].

The host gives the mail server 5 minutes to answer. If it doesn't, the VM is stopped and the plane is `failed` with
the reason; the disk stays, and it is tried again after 30 s, then ever more rarely, up to once an hour.

What the settings must say, and why:

| Setting | Value | Because |
|---|---|---|
| Listeners | imap 1143, submission 1587, lmtp 1024, http 8080; none else | Defining any stops the default public set [M] |
| Trusted PROXY source on all four | `172.16.0.1/32` | Only the host may name a client address |
| TLS | off on all | The host has terminated it; the session never leaves the machine |
| Plain-text sign-in | IMAP `allowPlainTextAuth` on; SMTP `saslMechanisms` = plain, login on the submission listener only | Both refuse by default on a session without TLS [M: works with these] |
| Sign-in required | on submission, not on LMTP | By default any port but 25 asks for it, which would refuse the host's deliveries [R] |
| Header `From` | a system Sieve script at the DATA stage: must equal `MAIL FROM` on submission | §6.1 |
| Resolver | custom, UDP only | No start-up probe. Nothing needs DNS |
| Relay route | `172.16.0.1:587` for every non-local domain | The only way out |
| SPF, DKIM, DMARC, ARC, reverse-DNS checks | off | The edge did them (§5.3); the VM has no DNS |
| DNS block lists, rule downloads, IP database, web admin download, URL fetches, push subscriptions, ACME, DKIM signing | off | Each is a connection from the VM to an address someone else chose |
| Automatic IP bans | off | Their default is permanent [R], and they would ban on the host's word |
| Inbound throttles | one, disabled | An empty list brings the defaults back |
| Caches (messages, large messages, large groupware) | 32, 48, 32 MiB | The defaults add up to about 1.6 GiB [R] |
| Connections per account | 64 | Phones and desktops open several each |
| Delivery retry for local mail | 30 days | The host's quota check (§5.2) should leave it nothing to do; it alerts on any entry older than an hour |
| Password sign-in for users | impossible in practice (§4.4) | |
| Sieve `redirect`, `x:MailRule` forwarding, calendar alarm mail, public booking pages, file storage | off | §6.5; not offered |

### 3.4 Data disk

- One image, one writer, never mounted by the host, like every data disk. It holds the rhypedb tree and
  the message-body files.
- **Sized from promises, not use:** `512 MiB + 1.25 × the sum of mailbox quotas`. The disk grows when an
  admin adds a mailbox or raises a quota, at that moment, with a cold boot. So ordinary mail can't fill
  it: a mailbox reaches its own quota first.
- **Deleted mail needs a bound of its own.** Quota comes back at the delete, the body goes at the next hourly cleanup. Someone
  storing and deleting in a loop can fill the disk in between. Before customers (§13), Stalwart must count what isn't cleaned
  up yet: a mailbox's use plus that stays under 1.25 × its quota.
- The image is sparse. The project's storage quota counts its full size, as for other disks; billing
  counts what is in use. Adding a mailbox or raising a quota is refused when the size the disk would
  need doesn't fit beside the project's other files. Deleted mailboxes count until they are purged.
- **A disk belongs to one plane (`mbx_id`), not to a project name.** The plane is marked
  `vm_recorded` before anything of its VM is made on the host. Deleted, the mark goes with it to its
  purge record, which stays until the server has removed the VM and its files; until then no newer plane
  of that name may run.
- **A file beside the disk names its plane**, written before the disk is made. A control store put back from
  a backup may know less than the disk does, so a disk that names another plane, or none, is neither
  booted nor deleted.
- **No room on the host to grow it:** the VM goes on with the disk it has, and growing is tried again.
- Should it fill anyway, rhypedb refuses writes, keeps reading, and recovers by itself when space
  returns [R]. Then LMTP answers `4xx` and the host keeps the message (§5.4).

### 3.5 Memory, sleep and how many fit

**512 MiB and 1 vCPU.** Stalwart alone peaked at 153 MiB. The whole VM with its Firecracker, as its jail's
cgroup counts it against the limit of 640 MiB [M]: 200 MiB after a first boot, 204 with 100 IMAP sessions in IDLE and
214 with 300, over eight mailboxes. Filling the disk with messages of 8 MiB takes it to the limit: 510 are the guest's,
which by then has used all its RAM, its own page cache included, and 123 the host's cache. Nothing was killed. Just
woken it is a few MiB, as pages of the snapshot come in only when used and are partly counted elsewhere: no figure to
plan with. Whether 384 MiB would do hasn't been tried.

**What the search index takes is bounded, whatever the letters hold** [M]. It is written in steps of at most about
64,000 words and one letter more, and 12 MiB of what was there before; text for it is collected up to 8 MiB and one
letter more. In the VM, 400 letters of 1 MiB of nothing but new words, stored as fast as one connection takes them, bring
the program to 118 to 132 MiB of its own memory, read in the VM every 20 ms, in four runs; ordinary text to 53.

A first boot takes 8 to 9 s until clients are served, a wake from a snapshot 0.4 s [M].

**The role runs jailed, with hard limits on memory, CPU and processes, from its first version.** It
parses hostile mail all day. PR 4 doesn't merge without a test that shows each limit holding.

- **Awake while someone is connected.** An open client session or a delivery holds the VM. After 5 idle
  minutes it hibernates as the others do. Any phone with push keeps it awake, so plan for mailboxes in
  use being **always on**; sleeping only pays for unused ones.
- It isn't hibernated while its outbound queue is non-empty; after an hour of that it is allowed to
  sleep and is woken hourly until the queue is empty. **Until the host can ask for the queue and sees deliveries (PRs 5
  and 6), a mail VM never sleeps by itself**, only at a stop of the server.
- Timed jobs (expunge at midnight, body cleanup at 04:00) don't run while it sleeps. Whether they catch
  up after a wake is [A]: PR 4's pass didn't look.
- **Memory is reserved when mail is enabled for a project, not when the VM wakes.** A new server
  setting, `--mail-vm-budget-mib` (default 0: none), is the total. Enabling beyond it is refused with a
  clear message to the operator, and the customer hears only that mailboxes aren't available now; a wake
  is never refused for memory. A plane that is off, revoked or deleted gives its memory back once its VM
  is proven gone; a `failed` one keeps it, as it is to be tried again. Mail that can't be delivered because the host is
  full is worse than a project that must wait.
- How many fit: `budget / 640`, the VM's memory limit (512 for the guest, 128 for the VMM), so a 16 GiB
  budget holds 25 projects.
  Each also uses one of the host's 253 VM addresses.

### 3.6 Upgrade and rollback

Stalwart checks its schema version at start and refuses a newer or older one [R], and a store that has
done a range delete can't be opened by rhypedb 0.4.0 or older. So **going back means going back to a copy
of the disk**, and the copy is only useful while nothing new has been accepted:

1. Close the gate, **in all three directions**: clients get a "try again" refusal, inbound waits in the spool, and
   `172.16.0.1:587` answers this VM `451`. Without the last, the new version would send its queue during the
   checks, and the old one would send it again after a way back.
2. Stop Stalwart cleanly, stop the VM, copy the image beside itself (sparse; space checked first).
3. Boot the new layer with the gate still closed. Check: management answers, domains, accounts and the bytes each
   holds match the ones read before step 2 (§8.2 has no message count), a probe message to an internal mailbox
   arrives and reads back. An account may hold a little more, for what was on its way in when the gate closed.
4. **Good:** open the gate; the copy is deleted after 7 days. From here only forward.
   **Bad, or no answer in 5 minutes:** put the copy back and boot the old layer. Nothing was accepted in
   between and nothing sent, so nothing is lost or doubled.

The step reached is recorded in the control store before each move (`store/mailbox_upgrade.rs`), so after a
restart in the middle the next server undoes it. A plane with an unfinished record can't become `on`, and its
VM runs for the upgrade only, also after a revocation and a new approval: first the old disk is put back. The
copy's inode is on record: a disk that has it is the copy, already back in its place. If neither file is that
copy, nothing boots and nothing is deleted: the plane is `failed`, and the operator has to find the disk. The
metadata image of before is kept too, so that a server start in the middle keeps the old layers. Copy and image
count in the project's storage quota and in the host's room. An upgrade they don't fit in, or for which there is no
newer layer, is refused before anything is changed: the old version isn't restarted, its clients keep their sessions,
and the gate opens again. Copy and image are **not billed**, for the customer didn't ask for them. A file beside the
disk says that its version passed the checks: such a disk is never replaced, even if a control store put back from a
backup is of the middle of that upgrade (`mail_vm/upgrade.rs`). A second upgrade within
the 7 days needs the operator's word that the earlier copy may go. VMs are upgraded one at a time by an
operator command, first the platform's own project, and a failure stops the run. Downtime is mostly the copy,
so it grows with the disk [A].

**The command** (`jkbase mail admin upgrade <project>…` or `--all`) only begins an upgrade and looks on: the server
does it by itself, and `mail admin planes` tells how the last one went. A run skips who has the newest version, so it can
be repeated; with `--all` it leaves out mailboxes that are off or revoked. One that is `failed` or `starting` stops it.
`--give-up-copy` is only for projects named, and gives nothing up where there is no newer version. The request says which
upgrade the caller knew of last, so asking again after a lost answer begins no second one.

## 4. Client access

### 4.1 Names and certificates

**Each project gets one name that always works: `<mbx_id>.mail.<platform>`**, for IMAP, SMTP, CalDAV and
CardDAV. `mbx_id` is a random id made when mail is first enabled, never used twice. Why not something
friendlier:

- The project's name can be deleted and registered by someone else. Old clients would then send their
  passwords to the new owner's VM.
- One shared name for everybody says nothing about which project a connection is for. The host would
  have to parse each protocol's login to find out.
- A name in the customer's domain needs DNS they may get wrong, and a certificate per name. So it is an
  extra (below), never the only one.

People rarely type it: it comes with automatic setup (§8). The certificate is a `*.mail.<platform>`
wildcard, issued as `*.db.<platform>` is (`tls/mail.rs`), but only while the ports are switched on. `mail.<platform>` itself stays the
edge's page host, with the apex certificate.

**Readable names, beside it** (`store/mailbox_server_names.rs`, `api/mailbox_server_names.rs`):

- **In a customer's domain:** one label in front of a verified mail domain of the project, such as `mail.example.com`; one at a time
  per domain. The customer makes it a CNAME to the random name.
- **On the platform's own domain:** `imap.<platform>` and `smtp.<platform>`, together, for the project that holds the grant (§9).

*When one leads to a project.* Asked anew in the host's tables at every connection, twice (§4.2), so nothing has to be told when one
of these ends: the project has the plane the name was set for, and is approved; the domain is verified, and its binding holds; no
website has the name. A website's verified address wins, and the project is told so. Still only the TLS name decides; no login is read.

*What an old client's password can reach.* Program settings outlive ownership, so a readable name, unlike the random one, can come to
mean somebody else. What happens:

| What ends | The name |
|---|---|
| The domain is removed, or the grant withdrawn | leads nowhere at once: the connection closes before the client is greeted, so it sends no password. It leads again if the same project gets the domain back |
| The domain moves to another project | the same; **the new project can't set that name while the old one's mail exists**, unless the old one gives it up (`rm --release`). Any other label is free to it, so nobody is stuck |
| The project's mail, or the project, is deleted | is free: every password it was used with died with the plane |
| The project removes the name | leads nowhere, and stays tied to that project's mail as above |
| The name never pointed here | is free: no client can have used it |

What this can't prevent: whoever controls a domain's DNS can point the name at a server of their own and collect passwords there. That is
so for every mail provider. In the same way they can make the name a website on jkbase, which gets what old calendar programs send
there; the mail ports never lead to a website. The hold keeps jkbase from passing a name's *mail* on by itself.

*Certificates.* Exactly the name, by HTTP-01, into the same per-host store, renewals and budgets as a website's (`tls/tenant.rs`),
charged to the project's owner. **None is ordered, or renewed, before public DNS leads here:** the name's addresses must be there and all be
among the random name's, so one behind another provider's proxy, or with a stray `AAAA`, counts as elsewhere. A failed lookup changes nothing.
A wrong setup therefore costs no order and no strike. HTTP-01 puts no record in the customer's zone, and their CNAME takes a wildcard's answer
away from that one name and what is below it only (RFC 4592). The mail ports show the exact certificate, never a website's or a customer's wildcard.
The platform's two names need none: `*.<platform>` covers them.

*When it is offered.* Automatic setup, the setup page, the profile, the CLI and the SRV records say the readable name for addresses of
**its own** domain, while it leads here, the last DNS check (every 5 minutes, or on demand) said so, and its certificate is loaded.
Otherwise the random name, which never stops working. DNS checks are kept in memory: just after a start the random name is offered.

*An older build* doesn't know the table, starts, and serves the random name alone; clients set up with a readable name can't connect until the newer
one is back. So it is no need (`docs/start-check.md`).

### 4.2 The ports

993, 465 and 587 are three more systemd socket units adopted by jkbase-server, so upgrades keep them
listening. (143, 110 and 995 stay closed.) They bind the public address, not `0.0.0.0`: the bridge's 587
(§6) has its own socket. Off by default; switching them on and off, and every limit: [mailbox-client-ports.md](mailbox-client-ports.md). `mail_ports` in
`jkbase-proxy` does this for each connection:

1. Check the per-IP and global connection limits, before anything else.
2. **993, 465:** TLS handshake within 10 s. The mail listeners have their own ALPN list over the shared
   certificate resolver (`imap`; `smtp`), and show the mail certificate or none.
   **587:** the host itself speaks the few lines before TLS: greeting, `EHLO`, `NOOP`, `QUIT`, `STARTTLS`.
   Anything else gets `530`. Bytes already buffered when `STARTTLS` arrives close the connection
   (command injection), as the edge does today.
3. The server name must be a known `<mbx_id>.mail.<platform>`, or a readable name that leads somewhere (§4.1), of an approved project with the gate open.
   No name, or any other, closes the connection with no reason given. A known one whose mail is
   starting, upgrading or failed, whose slots are full or whose VM can't be reached is told to try again (`* BYE`, `421`).
4. Take a slot for the project, wake the VM, connect to the plain port on its private address, send a
   PROXY v2 header with the client's address and the TLS mark, and copy bytes both ways. On 587 the VM's
   own greeting is read and dropped, since the client has already had one.

The host reads no byte of IMAP, and of SMTP only the lines before TLS. The plain session crosses only the
VM's own tap device; VM-to-VM traffic is blocked.

At a server upgrade, silent sessions are cut almost at once. One with bytes moving, or whose client may be waiting for an answer, gets up to 3 s. Clients reconnect.

### 4.3 Limits at the door

| Limit | First value |
|---|---|
| New connections per IP (IPv6: per /64) | 60 a minute |
| Open connections per IP and project | 100 (an office behind one address) |
| Open connections per project | 500 |
| Open connections in all | 8,192 |
| Time from accept to a finished TLS handshake | 10 s |
| Wrong passwords per IP and project | 20 in 10 minutes, then refused for 15 |

The last is one count over the mail ports, calendars and contacts. For calendars and contacts the host
sees the VM's `401`. For the mail ports it goes by the VM's own `auth.failed` events: the agent reads
them from the mail server's log and keeps the client's address and port alone, and the host asks for them every 2 s. The VM isn't
trusted, so **what it reports can only affect its own project**: it may lock an address out of itself,
never out of another project. Limits that cross projects use only what the host saw.

While an address is refused, no new connection or request of its reaches or wakes the VM. Sessions it
has open go on, as others may be behind it; one that gives another wrong password is ended. Signing in doesn't reset the count, or guessing would be free for whoever has
one mailbox. So a device that keeps trying an old password shuts out its own address for that project,
again and again until it is corrected, and no other address.

The console is to show failures per mailbox and the refused addresses, and clear them. That isn't in the
console yet, as no API gives them; the API is a piece of its own.

### 4.4 Passwords

- **Nobody chooses a password.** An account is created with a random primary password that is thrown
  away unseen. What people use are **app passwords**, one per device, made by Stalwart, shown once.
- That leaves nothing for credential stuffing to try: the secret is random and long. So **an account
  never locks**, and nobody can lock a colleague or a customer out by guessing on purpose.
- Each is created with a *replacing* permission list: sign in, IMAP, submission, CalDAV, CardDAV.
  Without that a stolen app password can create another and outlive its revocation [M]. That the list
  takes away exactly this is [A: PR 5 tests each forbidden call].
- The admin needn't see it: **a setup link**, valid once and for 7 days, shows the mailbox's owner their
  app password, the server names and a profile for Apple devices. The link's secret is in the URL's
  fragment, so it reaches no log, and a `GET` spends nothing: only a button does. The admin sees that one is open, since
  when and until when, and can cancel it.
- Each carries **a random tag from the host in its description**. Stalwart numbers them "highest so far plus one" [R], so the
  number of a revoked one is given out again; the host knows a password by its tag, never by its number.
- For the same reason, revoking one **cuts all open sessions of the project**. A session is renewed by number, so the revoked
  device could live on under its successor's. The other clients reconnect by themselves.
- jkbase stores no password and no hash. They pass through once, on the management call.

### 4.5 Calendars and contacts

`https://<mbx_id>.mail.<platform>`, or a readable name (§4.1), comes to the existing proxy, which hands these names to a path of their own before
its ordinary routing (built: `jkbase-proxy/src/mail_dav/`). It wakes and holds the mail VM and not the app's, on the VM's port 8080.
DAV's methods pass, all others get `405`.

**Only these paths pass; all others are `404` at the proxy:** `/dav/cal`, `/dav/card`, `/dav/pal`,
`/dav/itip` and what is under them, `/.well-known/caldav`, `/.well-known/carddav`. The host answers the last two
itself, by sending the client to `/dav/cal` or `/dav/card`.

- The test is on the raw path. One with `..`, `//`, `\`, or an encoded dot, slash, backslash or percent
  is refused, so the proxy and Stalwart can't disagree about what a path means.
- **Not `/jmap`, `/api`, `/auth`, `/admin`, `/account`, `/metrics`.** Management *is* JMAP, on `/jmap` [R].
  Blocking the admin page alone would block nothing. Offering JMAP to clients later needs a filter in the
  fork that refuses management on a public listener, not a path rule.
- Request bodies up to 25 MiB. The host tells Stalwart the client by a PROXY header, as on the mail ports: one
  connection per client, never shared. Stalwart ignores `X-Forwarded-For`, which it would believe from any peer.
- `Destination` (of `MOVE` and `COPY`) and the places named in `If` pass the same test, and must be on the same host.
- Headers pass by name, both ways. Of a request: what DAV needs, so nothing that claims to say who the client is. Of an answer:
  no cookies, no policies, and a `Location` only to a path that itself passes.
- **The host can't tell a right password from a wrong one; the VM's answer does.** Without a password nothing reaches the VM.
  With one, an address that hasn't been let in within 7 days wakes the VM only within a small hourly budget that all such addresses
  share, and doesn't hold it awake. The price: somebody who knows the name can use the budget up, and then a phone at a new address
  waits until the VM is awake for another reason. Too many `401`s shut an address out of that one VM for a while.
- It asks for a closed sign-in and is cut like the mail ports (§4.4). Each request is one connection to the VM.
  Limits: [mailbox-client-ports.md](mailbox-client-ports.md).
- The agent's own HTTP handling isn't in the way: in this role port 8080 is Stalwart's.

## 5. Inbound

### 5.1 The path

`jkbase-mail` stays the only MX and does everything up to its fsynced spool as in Phase 1. The edge may
not reach VMs (its unit denies the private range), so **jkbase-server relays**, as it does for app mail:
wake, connect to LMTP on 1024, PROXY header naming the host itself, one transaction per
recipient, which Phase 1 already splits. The VM refuses LMTP from any other address for good (`550`), as that would be another
VM's; the checks on the original sender's address are the edge's, and done.

`250` means the message is in Stalwart's durable queue. Only then does the edge drop its copy. A crash
between the two can deliver twice, never zero times.

### 5.2 Who is a recipient

The host's own table answers at `RCPT`, with the VM asleep:

1. Lower-case, canonical form as in Phase 1; `+tag` removed.
2. Exactly a mailbox or alias of an approved project: **mailbox**, then by its state:

   | State | Answer |
   |---|---|
   | `active`, and **the VM has confirmed that this mailbox exists there** | `250`, if there is room |
   | Not confirmed yet; the VM refuses this mailbox; or the VM has been down for over an hour (§5.4) | `451 4.3.0`: the sender tries again |
   | Any, while the project's mailboxes are switched off (§8.7) | `451`: the sender tries again |
   | Suspended | as `active`: only signing in is stopped [M: it still takes deliveries] |
   | Deleted | `550 5.1.1`. The address stays taken until the purge, 30 days later |

3. Otherwise the project's `[mail.inbound]` rule, if it takes the address: **app**, as today. A mailbox
   always wins over a catch-all, in any state, so a deleted one's mail never falls to the app.
4. Otherwise `550 5.1.1`.

**Room** is the quota minus three things: what the VM last reported in use, what it holds queued, and **what the host has
accepted for this mailbox and not yet delivered**. Without the last, a VM that is down for an afternoon would let far more
through than fits. No room: `452 4.2.2`, so the sender's server waits and tells its user.

Before each hand-over the host asks again, delivers to one mailbox one message at a time, and **keeps the message in its own
spool if it won't fit** (§5.4). That matters because LMTP says `250` for a full mailbox and then holds the message
inside, where in the end it would expire with no one told. Stalwart's own quota is set 10% plus 64 MiB above the host's, a
margin for calendar data and drafts that arrive meanwhile. A lying VM can only fill its own disk.

`postmaster@` and `abuse@` of each mailbox domain must work (RFC 2142): the first mailbox gets them as
aliases, and an admin can move them but not remove them. Deleting their holder hands them to another mailbox there. Not on the platform's domain (§9).

### 5.3 What the VM may believe

The edge is the only verifier. For a mailbox it **removes every `Authentication-Results` header**, not
only those with our name, then adds its own. It also removes and re-adds `X-Jkbase-Auth: pass|fail|none`,
a single word for a rule in the VM to act on: `fail` from a domain whose policy is `quarantine` goes to
Junk. (`reject` never got this far; a failure under policy `none` is `none`.) A header with
a line that is neither a field nor goes on from one is refused (`550 5.6.0`): readers differ on where such a header ends, so the
author we checked might not be the one shown. A script for the whole system files on it (`images/stalwart/settings.json`). The filter's own
thresholds for discarding and rejecting are pinned to off: a letter it dropped would have had its `250` [M].

Stalwart's filter then scores content and learns from what each user moves to or from Junk. Its rules
that need DNS don't fire.

### 5.4 VM down, or full

Woken on demand. Anything but a `250` leaves the message in the spool, retried as in Phase 1. A `250` doesn't mean there was room: the mail
program takes a letter for a full mailbox into its own queue. So the host asks the VM what the mailbox holds before each letter, and
offers only what fits. **At the edge, mailbox copies have a
spool directory and a dispatcher of their own** (`inbound/mailbox/`): a VM that hangs takes no delivery slot from app mail, and an
older edge binary, which can't read them, doesn't touch them. The host's ceiling counts both spools. The question is then **whose
trouble it is**, and a customer's message can't answer that: one bad message or one full mailbox would speak for everybody.

**The VM's: asked with a message of our own.** While anything waits after a failed try (not one that only lacks room), an earlier probe heard nothing, or the project is shut, the host delivers a small probe every 5
minutes to an internal mailbox made at first boot, and deletes it again. A `250` proves waking and LMTP, not that the letter was filed: the program says it for an account that may take no mail, too [M]. **After an hour with no
good probe, all the project's mailboxes get `451 4.3.0` at `RCPT`**; the sender's server then holds the mail and in the end tells the
sender, which we never may. The first good probe opens them. A stopped VM (off, revoked, upgrading) isn't probed.
A `250` for any customer's message counts as a good probe too. **A probe refused (`5xx`) at its `RCPT` or later isn't the VM's trouble**: it
is up and the internal mailbox is broken, so the host makes that one anew and alerts if it can't. Otherwise one bad message and a broken probe
mailbox together could shut a healthy project, and the `451` would then keep out the very mail that could open it again. A `5xx` before that, to the greeting, `LHLO` or `MAIL`, turns everybody away
and is no better than silence. So the hour counts from those and from probes that got no answer or a `4xx`, a refused one ends it, and a project already shut opens on a refused probe as on a good one.

The hour is the time between probes that followed each other, kept in the plane's row: a restart goes on counting, and a server that was down, or a
clock that leapt, hasn't listened meanwhile. **At most 8 probes run at once**, one a project, whoever waited longest first, and at most 4 of them
to VMs that were silent or slow last time: after a restart, when all are due, they are spread, and those that hang don't keep the others from theirs.

**No VM can hold up another's mail.** At the edge and in the server each mail VM has a first slot that no other's letters take (32 of them), and up to
two more out of a small shared pool. After a slow try (20 s) it has only its first and rests as long as the try took, then twice as long each time, up to 5 minutes.

Tries that were slow but got the letter in don't add up: the rest stays as long as the try.

**A VM that takes nothing now is no word against a letter.** Asleep, waking, down, busy, or a `5xx` before `MAIL`: the server says `retry` with `soon`,
the letter's wait doesn't grow, and the edge asks that VM again a minute later, for a letter or two, not for all. So mail goes within
minutes of its being back. What happens from `MAIL` on, a VM that then falls silent included, may be the letter's doing and doubles its wait, up to an hour.

**The server doesn't hold a message**: it passes each piece on to the VM as it comes from the edge, and sends LMTP's closing line only once length and
hash are right. A message that breaks off or turns out wrong is never complete, so the VM files nothing.

**A spooled message that is damaged** (another length, other bytes) would be refused by the server for ever. The server checks the bytes whatever ended the try. After 6 looks a minute or more apart, and an hour, that all found it so, it is
settled like one whose file is gone: a `mail_lost` on record, and the copy goes. A file that can't be read counts for neither. If
the whole `bodies/` directory is gone while messages are on record, the edge doesn't open the mailbox spool (mailboxes get `451`, app mail runs):
that is a disk or a path to put right, not thousands of losses.

**Edge and server of different ages** lose nothing, and app mail is byte for byte the same with either:

| | Old server | New server |
|---|---|---|
| **Old edge** | as it was | `soon` is a field it skips: waits grow to an hour. One from before mailboxes is never told of any |
| **New edge** | No `soon`: waits grow to an hour. A server that doesn't know a lost message answers `400`: the copy stays, asked every 4 hours | as above |

**One mailbox's: only that mailbox waits.** Its colleagues' mail goes on.

| What happened, with the project open | That mailbox at `RCPT` | Its spooled mail |
|---|---|---|
| **Refused** (`5xx`) at the VM's `RCPT`. The host accepted it from its own list, so the two disagree | `451` at once, until the VM is seen to have it: it takes the mailbox at `RCPT` (whatever becomes of the letter), says what the mailbox holds, or, with no refused copy left to try, the reconciler has confirmed it | Held. The reconciler repairs the mailbox, then it is tried again. Operator alert |
| **Won't fit** (user's own uploads, a lowered quota) | `452 4.2.2` | Held, not offered to the VM. Tried when use falls or the quota is raised |
| Any other failure, `5xx` after `DATA` included | open: it may be this one message | Held, with backoff |

**Removed since it was accepted.** A spooled copy names the *mailbox* it was accepted for, not only the address, and is delivered to that
mailbox's main address, which never changes; the address the sender used goes along in a header. So:

- *Alias removed or moved:* no effect. The mail goes where it was accepted for, and the VM is never asked about the alias.
- *Mailbox deleted:* held, not offered to the VM, whose closed account takes no mail. `undelete` has it delivered. The purge takes
  whatever is still held or set aside with the rest, and the change log says how many letters that were.
- *Domain removed, lost or taken over:* the same, and the account keeps its address until the purge. Phase 1 drops such mail, on the edge's report
  (`409`) and at delivery; mailbox copies must not take that path.
- *Project deleted:* its spooled mail goes with it.

**Accepted mail isn't dropped at 3 days**, as app mail is, nor on a final answer (`inbound/dispatch.rs:456`):

- From the first hour the console shows what is held, per mailbox, and why, and the project's owner gets a message.
- **Its record must live as long as it does.** Today the store forgets every inbound row 30 days after acceptance, in any state
  (`store/mail_inbound.rs:247`), then answers `409`, on which the edge drops the copy. Rows of mailbox copies are exempt until
  settled, and then kept 30 days **from settling**, not from acceptance: if the edge missed the answer to a delivery on day 43, its next try must
  hear "delivered" and not find the row gone. PR 6 tests both.
- **The edge drops a copy on three answers only**: delivered, deleted by the rules here, or **purged**. A fourth is for a copy whose message the edge has lost
  (its file gone for an hour, and the directory there): it says so, the server records the loss, logs an error and enters it in the project's change log, and answers **lost**. A `409` isn't one. Deleting a project removes
  its rows, so "purged" needs a record of its own, kept 60 days, longer than any copy lives: the purged mailboxes, and the `<mbx_id>` of deleted
  projects. **Never a project's name**, which the next owner can take at once: their new mail would be dropped as the old one's. A mailbox's
  id is the host's own (§8.1), as random; the host's answer at `RCPT` gives both and the spooled copy carries them. No row and no such record: hold and alert.
- After 14 days a copy is **set aside**: out of the queue and the project's ceiling. The owner is told again, and can have it
  delivered once the cause is gone (`mailbox held`). The edge asks about it every 4 hours, so that takes up to 4 hours. Set-aside mail
  can fill at most as much again as the project's ceiling. 30 days after the owner was told, it is deleted, and recorded.
- **Nobody loses mail without having been told twice.** A copy is set aside only once its owner was told that it is held, 6 days before at least, and the 30
  days begin when the second notice went. Told means that the provider took the notice; if it comes back, the copies it told of
  count as untold. While none can be sent, all of it waits.
- **A wrong clock deletes nothing.** The days are counted, not taken from dates: the server sums up its own running time, by the machine's
  monotonic clock (`store/mailbox_age.rs`). What passes while it is down doesn't count, so mail can only wait longer. The count
  stands still, and begins anew after, while the mailbox is deleted, the project's mail is off, or a restored disk isn't fit to serve yet (§7).
- **Notices** go to the owner's sign-in address, on a provider tenant of the platform's own (`prj-platform`, from
  `notices@unsub.<suffix>`), never only into a mailbox of the project, which may be the one that is down. One tells of everything
  new in a project: held, set aside, lost, shut. At most one a day, or one in 6 hours if mail was lost or shut out; one a week to an
  address that sent one back. The server decides, the edge has the words and sends. They name numbers and the project's own
  mailboxes, never a sender or anything else a stranger wrote, and have no link. A lost letter that is found again is no longer told of.
- **With mailboxes switched off** a project that has some keeps the console's tab, which says so: what is held can be seen and deleted, and
  is neither delivered nor aged.
- **The change log** (1,000 entries) counts letters: one entry a day per mailbox, person and kind. If entries of lost or deleted mail
  are too old to be kept, their letters stay in a sum at the log's end.
- **One mailbox may use a quarter of the project's spool ceiling**, set-aside mail included; past that it alone gets `452`. Else its pile would
  fill the ceiling and stop its colleagues after all. The ceilings per project and for the host still hold: there, `452`.

## 6. Outbound: the `personal` stream

### 6.1 Admission

`172.16.0.1:587` admits a third kind of sender: the `.mail` VM, known by its address as today. **The
stream comes from the role, never from a header:** a mail VM is always `personal`, an app VM can't be.

For each message the edge requires:

- header `From`: one address, equal to `MAIL FROM`. Stalwart ties `MAIL FROM` to the signed-in user [M] but
  not the header, so one colleague could write as another;
- a `Sender` header, if there is one, names the same address;
- that address is exactly (no `+tag`) a mailbox or alias **in the host's list**, and the mailbox is active. Its domain is verified
  and bound at that moment, asked in the transaction that admits the message: aliases stay in the list when a domain is
  removed. A subdomain of a verified domain doesn't count;
- the project's mailboxes are on;
- the project is approved for outbound. Without that, mailboxes receive and write to each other only, and
  the console says so. `mail approval approve --with-outbound` grants both at once.

What waits in the spool is asked again before it goes, by **the same rule** (`store/mail_letter_sender.rs`), so that the gate
takes nothing the edge would then throw away. It has three answers:

| Whether this address may send now | New letter | Letter already accepted |
|---|---|---|
| Yes | `250` | goes |
| Not now: paused; the stream or exactly this domain isn't at the provider (yet, or lost and being made again); a row only a newer server understands | `451`, the VM keeps it | held, asked again every 5 minutes; after 24 hours failed, `expired` |
| No: approval, domain, mailbox or alias gone, or the mailbox suspended | `550`, the VM tells the writer | failed, with that reason |

What only one side asks, on purpose:

- **Only the gate:** whether mailboxes are on, caps, burst and size. An accepted letter was counted then, and goes: switching
  mailboxes off, or a mail server that fails, doesn't lose it.
- **Only before it goes:** whether the address is still the same mailbox's (one that moved to a colleague takes no mail along)
  and the approval the same one.
- **A recipient refused for bounces** refuses a new letter; from an accepted one it is taken off, and the rest go (§6.3).

An accepted letter can also fail at the provider (refused for good) or with the edge's disk (its body lost). Each of these ends is in
the project's send log, among the failures, with its reason and mailbox, and the writer gets a notice (§6.3). So does the writer of
one that is still in a state only a newer server understands after the 24 hours: that record stays as it is, and the notice says
that we can't tell. If the record itself is gone (the project was deleted, or the control store restored to before the letter), nobody
knows whose it was, and only the edge's log has it.

Mail between two mailboxes of one project never leaves the VM, so there the Sieve script of §3.3 checks the header [M, but for
a bare CR: PR 19 of §13]. A hostile VM can skip it, but that only fools its own project.

So a VM that is wholly taken over can write as its own project's mailboxes, within its caps, and nothing else.

As built (8b, first part): the attestation names the VM's role with its project (`mail_attest.rs`), and
`Store::authorize_letter` is the mail VM's gate, `authorize_mail_send` the app VM's; each refuses the other's. A mail VM is
let in even while its project can't send, so a pause is a `451` its server waits out, not a `554` it would bounce waiting
letters on. "Not on yet" and "not provisioned yet" are `451` too. Its mail key is of no use there, and an empty
`MAIL FROM` is refused. A letter may be 25 MiB. Letters share no room with app mail: they have their own read
and parse pool (`api::LETTER_POOL`, per project), a quarter of the spool at most (an eighth of that a project), and their own
worker (`worker/letters.rs`), one letter a project in each round. The server names no mail VM while mailboxes are switched off.

### 6.2 One message, one submission

Phase 1 sends one copy per recipient. For a person writing to six colleagues that shows each of them a
message that arrived alone, and costs six times the upload. `personal` calls SES once with all envelope
recipients (SES allows 50).

Stalwart hands a letter over once for each recipient *domain*, so a letter to people at three domains is three
submissions with three provider ids, each for everybody at its domain. `To` and `Cc` name everybody in all of them.

The send record therefore has one provider id and many recipients. Bounce and complaint events name the
recipients they are about; those are matched to the record's, and one that isn't in it is ignored
(P0-MAIL-9 holds). `Stream` gets a third value everywhere it is matched: `mail_edge.rs:49`,
`mail/provision.rs`, `store/mail_sends.rs`, `mail_outbound.rs`, `mail_events.rs`, the edge's `submit.rs`. An older
binary can't read a record with it, so the reader (8a) ships one release before the writer (8b). The day's traffic counts every recipient, and the bytes once.

`personal` has its own SES tenant and configuration set, so its gate can't be tripped by marketing. That makes
three per project instead of two: SES's default quota of 10,000 then holds about 3,300 projects.

As built (8b, second part, `mail/provision_personal.rs`):

- **Only a project with mailboxes has the tenant.** It is made once this build runs mailboxes and the project's are on, after
  every project's app streams in the same pass. Otherwise nothing of `personal` is made, called or written.
- **It stays** while the project may send, and is repaired also while its mail server fails: accepted letters still go, and making it anew would lift
  a pause of SES's own. A revoke or the project's deletion removes it, a half-made one too.
- **Its pause is set before anything can go out on it.** The admin's `mail outbound pause --stream personal` works where there
  are mailboxes; only the admin lifts it. The status shows the stream to the same projects.
- **A domain counts only once SES has verified it** (`GetEmailIdentity`: sending, DKIM and MAIL FROM), with the key it signs
  with now, and is asked about again every 6 hours. Before that SES refuses for good what it would take minutes later. No
  answer, a rotation or an older build's rewrite of the row means that letters wait; an answer that fails later changes nothing.
  A build from before this doesn't ask: after a rollback it hands a letter that waits here to SES, whose refusal is then final.
- **Should SES still say "not verified"**, the letter stays in the spool. An app's message does so only for minutes after its
  domain's identity changed, and else fails (`managed-mail-design.md` §4(d)).

### 6.3 Bounces, complaints, suppression

| Event | `personal` does |
|---|---|
| Address suppressed by another stream | Send. That person's choice about newsletters isn't about letters |
| Hard bounce | Count it in the gate. No suppression for the first two; a third in 7 days refuses that address for 7 days. People mistype, then correct |
| Complaint | Count it **once per message** in the gate. Suppress nobody: with several recipients at one provider it may not be clear who, and blocking a colleague for good is worse than one more letter |
| Refused recipient | `550` for that recipient only, at `RCPT` (`Store::letter_recipient`); the rest go. No answer: `451`, for that one |

The gate pauses only `personal`, on the same rates as transactional but never on fewer than 5 events, as
small numbers prove nothing: hard bounces and complaints each need their own 5.

Bounces of one address are kept in a table of their own, per project, not in the suppression list. When the third refuses the
address, the count starts afresh; bounces of letters sent before that don't prolong it. A recipient refused between `RCPT` and
admission refuses the whole message; one refused while the message waits is taken off, and the rest go. Nothing of `personal`
goes to the project's event outbox, which is for its app; the send log shows its envelopes, as for all outbound mail.

**The writer must learn of failures.** Stalwart reports a refusal at `RCPT` itself, inside the VM. For a bounce
that comes later the host delivers a failure notice over LMTP to the mailbox that sent it, and to no
one else. It goes to an authenticated sender, so it isn't backscatter (P0-MAIL-3).

As built (8b, third part; `store/mail_letter_notices.rs`, `mail/letter_notices.rs`): plain text from `postmaster@` the domain of the
writer's main address, **one for each letter and recipient**, whatever is reported later or again. It is made in the transaction that
records the failure, and kept until the VM has it.

| What happened | Notice |
|---|---|
| Expired, stopped by the rule of §6.1, body lost, refused by the provider at once | not sent, with the reason |
| Hard bounce | refused, with what the recipient's server said |
| Other bounce | probably not delivered; it may be an automatic reply |
| Rejected by the provider after it took it | not sent |
| Recipient taken off while it waited | not sent; letters to that address keep coming back |
| Complaint, delay, delivery | none |

- **Whose it is** is the mailbox id in the send record, never an address: an alias that moved to a colleague takes no notice along.
  The envelope sender is empty and a notice is no letter, so none is ever about a notice.
- **Mailbox suspended:** delivered. **Deleted:** it waits, as the mailbox may come back. **Purged,** or the project's mailboxes made
  anew: the notices are dropped. **Full, or mailboxes off:** it waits. After 30 days, as long as the send log has the letter, it is
  given up.
- **What the other server said** is a stranger's text: one line of at most 300 printable ASCII characters, no links, marked as theirs
  and only in the body.
- **Limits:** 100 wait for a mailbox; more are counted in one last notice. One project's VM gets a round of
  about a minute, at most once in ten; less often if it doesn't wake (up to an hour).
- **Turns:** projects stand in one line, eight served at once. In a round the mailbox whose last turn is longest ago gets one
  notice, then the next mailbox; the turn counts however it ends. A notice that isn't taken goes behind the mailbox's others.
  A mailbox that takes none rests for longer each time, up to six hours, and what fails for it meanwhile waits too. What each
  end of a try costs is the table in `mail/letter_notices.rs`.
- **Twice is once:** if the server stops after the VM took a notice and before that is written down, it goes again with the same
  `Message-ID`, and the mail program drops the second. A count is final once it is offered: what fails later is counted in a new one.

### 6.4 `Message-ID` and the Sent copy

SES replaces `Message-ID` on every message. The mail client files its own copy in Sent, with the id it chose. So
a reply refers to an id our user's client has never seen, and the thread breaks.

**Recommended and designed: translate at the edge.** The project keeps pairs (client's id, SES's id), written
with the send report.

- **Inbound to a mailbox:** ids in `In-Reply-To` and `References` that are SES's become the client's. The edge has
  already checked DKIM, and says so in its result header.
- **Outbound:** the client's ids in the same two headers become SES's, before SES signs. So the
  recipient's client threads our user's follow-ups too.

Only those two headers, only ids in this project's table, at most 50 a message. A lost pair costs a broken
thread, nothing more. Pairs live 400 days.

Not chosen: rewriting the Sent copy (the client wrote it and will not look again), saving Sent on the server
instead (clients then file two), or sending `personal` from our own addresses, which gives up the reason for SES.

A missing `Message-ID` is added at submission.

As built (8b, fourth part; `mail_letter_ids.rs` in the store, `letter_ids.rs` in the edge):

- **One id of the client's has several of SES's:** its server submits a letter once per recipient domain. A
  follow-up names the one whose recipients share a domain with its own, else the newest.
- **Whose pairs:** they are filed under the project's `mail_id`, which is random and never reused, and the server
  finds that by the send's record or the mailbox. The edge only says which ids a message names.
- **Signatures:** SES signs what the edge has rewritten; a signature by the client is taken off before that
  anyway, and PGP or S/MIME cover the body, which is not touched. On inbound mail the sender's DKIM or ARC may no
  longer verify. The edge verified it before, the VM checks nothing, and a user who checks by hand sees it.
- **A known limit:** if a letter reaches a colleague by way of an outside list, their copy has SES's id. A reply to it
  gets the writer's id in every mailbox of the project, so it threads for the writer and not for that colleague.
- **Never in the way:** the server is asked once, for 5 seconds at most. After any failure, and for ids it doesn't
  know, the letter goes as it is. A replacement that would make a line longer than 998 bytes, or a message larger
  than the server takes, isn't made.
- **A damaged spool file** is still found out: a message gets a new hash only if its file has the old one.
- **A crash** after SES took a letter and before the spool noted it: the letter goes again, as for all mail, and
  only the second one has a pair. From the spool's note on, the pair is written with the report, in one commit.
- **Bounds:** 20,000 pairs a project (about 500 bytes each, the oldest go first), 400 days, removed 500 at a time.
  A project that is gone loses its pairs within the hour.
- The rows are in the table `mail_global`, so an older server starts on the store and copies it.
- **To be confirmed with a real letter before this is switched on:** that SES's ids are
  `{its message id}@{region}.amazonses.com` (`email.` in us-east-1). AWS doesn't document it. If they aren't,
  ids go unchanged on inbound mail and follow-ups name an unknown id, so threads break as they would without this.

### 6.5 Caps, automatic replies, forwarding

- Per project: 200 recipients a day at first, rising like Phase 1's; 50 a message; 20 messages a minute. Per
  mailbox: 100 recipients a day, kept by Stalwart as a second line only.
- Size: 25 MiB as sent, where app submission has 10. People attach photos.
- **Forwarding to other addresses: not offered.** It would send other people's spam under our name. Stalwart
  rewrites neither the envelope sender nor seals with ARC [R], so forwards would also fail DMARC. If it comes, the
  host does it at the edge, only for mail that passed DMARC, with SRS and ARC there.
- **Holiday replies: offered, but not in the first release.** Stalwart sends them with an empty envelope sender
  [R], which the edge otherwise refuses. It will take one only if the header `From` is a mailbox, `Auto-Submitted` says
  so, and **the host itself accepted a message to that mailbox in the last 24 hours that passed DMARC, and whose header `From` and
  envelope sender are both exactly the address the reply goes to**; then one a week per pair and 50 a day per project. Checking only one of the two would let an attacker pass DMARC as themselves and aim the reply at
  someone else.
- Any other empty sender is refused. That is what keeps the VM's own failure notices from leaving.
- Calendar invitations go out as mail from the user, under the same rules.

## 7. Backups and restore

**The nightly whole-disk copy, as designed in [disk-backups-design.md](disk-backups-design.md), always on for
`.mail` and not a setting.** The tree, its log and the message bodies are in one image, taken block by block at one moment.
The guest's file system isn't frozen, as that would need the guest.
Restored, it is a disk after a power cut, which is what rhypedb's log and the fork's synced bodies are for.

Not chosen, §12.1.1's earlier plan: a snapshot inside the VM (`LsmTree::snapshot_to`) and then the bodies.

- Stalwart deletes bodies on its own schedule, files first and keys after [R]. Nothing holds that back while a
  copy runs, so a copy could name bodies it lacks.
- It blocks all writes while it flushes, and may wait behind a merge [R].
- The VM would be the one to say its backup is good. It isn't trusted to.

**Built (PR 13):** the job and its status. What happens in an upgrade, asleep, hung, off, revoked, deleted, in a
restart, a restore or without room is the table under [Mail disks](disk-backups-design.md#mail-disks). It is off wherever off-site
backups or mailboxes aren't configured.

Frequency and storage: nightly, 31 copies, sealed, off-site, about $0.14 a month per GB in use, all as in that
document. **All mail since the last copy is lost** if the server's disk is: up to a day's while copies are made, more if they are late, all of it before the first. Deleted mail stays in copies for about a
month; `jkbase backup` says what would be lost now, and how far a copy was checked. A disk with more than about 27 GB in use isn't copied, and is said to be too big.

**The keeper's check** (a throwaway microVM without a network) checks the copy's file system, judges the store's log,
has Stalwart's own program read the whole store once, then starts it on the store in a recovery run: every account is
listed, with its letters, folders, calendars, contacts, files, filter scripts, submissions, sender identities and vacation reply,
in a way that makes the server decode each. The bodies of letters, files and filter scripts are read and hashed, 2000 at random weekly and all of them in the
first check of each four weeks and in any after a bad one.

- **No count is compared.** It could only come from the mail VM, which isn't to be the one to say its backup is good.
- **The log is judged by us**, as the server drops it from where it stops making sense without a word. The engine syncs
  each group of commits before it writes the next, so a break with a whole commit after it that can't be of the same
  group is damage: bad. An unreadable end, no longer than one group can be and with nothing whole behind the break, is
  what a power cut leaves of the group in flight, of which nobody was told: good. **What good then promises:** all before
  the break is there, and no more. A log that lost its end in the middle of a write looks the same, with any amount of
  synced mail gone, as nothing in the store says how far its log must reach. So the verdict has a fact of its own,
  `newest_may_be_missing`: "opened and read; the newest changes may be missing, amount unknown". With something whole behind the break the copy isn't told. The argument is in
  `jkbase-copycheck`'s `mail_log.rs`.
- **A table the store lists and doesn't have is bad.** The server itself may open without it, after no more than a note.
- **The whole store is read by two commands of the shipped program**, `--export` with its files led to `/dev/null`, and
  `--console` told to scan what the export leaves out (the search index, the links to bodies). Each must say that it read
  every part. What the store's engine finds damaged on the way is bad. Neither decodes a value.
- **A good copy's words say what was looked at:** "the whole store read; mail, calendars, contacts and files listed, some
  (or each) of the letters, files and filter scripts read". The words are for operators and never parsed: the
  verdict has `whole_store` as a fact of its own, true if the whole store was read and calendars, contacts and files were
  listed. One without it is about mail alone, and an owner is told no more than that. If the full reading takes longer
  than a check may, some letters are read, and it says so.
- **A page too large is asked for in halves**, down to one, of whatever kind: the server refuses that many, has no memory
  for the answer (contacts with photos), or gives more than the check reads (64 MiB). It calls the second "unavailable", as
  any fault of its own, so its log decides: no memory halves the page; a wrong checksum is bad; a value whose checksum is
  right, or that has none, and that it still can't open may be of another version, and isn't told, as is a fault the log
  doesn't explain. N things of a kind take at most 4N + 22 questions, the lists of their ids included.
- **One thing too large even alone** (an event of 512 KiB in nothing but tiny values, say, which anybody can send as an
  invitation) doesn't end the check, or it would keep a mailbox from ever being confirmed. It is counted in the words, and
  the verdict then has no `whole_store`. A letter, file or filter script never is, as only the name of its body is asked for;
  if one were, the copy wouldn't be told.
- **A copy from before the server's first start was done** has no version in its store. It isn't told, and the words say so.
- **The queue proves less.** It is listed by when letters are due, and such an entry may outlive its letter. One without a
  letter is counted in the verdict and isn't bad, so a queued letter that was lost isn't found.
- **The program is the one a restore on the keeper's machine would run.** A store it is too old for isn't told, never
  bad; an older store it opens as an upgrade would, over a scratch disk.
- **Not seen:**
  - a log that lost its end exactly at the end of a commit;
  - a contact, calendar entry, file, notice, filter script or folder whose own entry is gone, even if something else still
    names it: the server lists the entries there are;
  - a value that reads well and says something else, unless the server lists it and it has a checksum of its own. Most of
    what a mailbox holds has one. A letter's flags and folders, its sort keys, the change log, counters, settings and the
    search index have none;
  - push subscriptions and the identities an account answers invitations with, which the server shows to their owner
    alone (a mailbox's role allows nobody to ask in its name), and those notices of changes to calendars that it doesn't
    list: all are read with the whole store, not decoded.
- **Not seen, and an item of its own:** damage only checksums of a table's blocks would show.

**Restoring.**

- *Whole project:* the exchange of files in that design, then boot with the gate closed.
- **What is built:** the hold on the plane's row (`store/mailbox_restore.rs`), the mark on the disk (`jkbase-mail-disk/src/restore_mark.rs`), placing a copy
  (`restore-disk --mail`, which with `--replace` ends the mail VM that still runs on the disk), and the driver of the steps below (`mail_vm/after_restore.rs`). Runbook: [restore-control.md](restore-control.md),
  "Mail disks" and "After a mail disk was put back".
- **The driver** is the keeper's: it starts by itself once the server runs. Held start; the mailboxes whose accounts the copy lacks are listed;
  accounts, states and app passwords as the host's table says; the results are noted, and nothing goes on unless they are; the queue is cancelled for
  outside and renewed for inside, both twice; then the end. A try has three hours. One that fails or is killed begins anew from the held start: each step
  can be repeated, and what is listed is listed once. A failure is on the row (why, since when, how often) and the pauses between tries grow.
- **What it did is shown** to the project's owner and the operator until the next restore (§8.3): the cancelled letters with writer, addresses and times,
  how many more there are, and the mailboxes made again. A letter that comes again for more people, because the queue was dropped or a mailbox deleted
  between two tries, is listed for them too. The owner sees "being restored", not why a try failed: that can name the host's own affairs.
- **The operator can give up the queue** (`Keeper::drop_restored_queue`), only of a restore whose steps have failed: then every letter in it is
  cancelled, also those to the project's own mailboxes. It is on record with who and when; the owner sees that and when. Asked too late, when the
  disk already says "through", it is refused, so what is on record was carried out. *Who* is the account the token was used with.
- **The hold.** While it lasts the plane is `starting` and only its end makes it `on`, `:587` refuses,
  no mailbox is purged, a deleted one can come back whatever its age, and waiting mail doesn't age. A mailbox that is deleted when
  it ends is kept for 30 days from then: store and disk may both be from before an undelete, and neither would know. Both are read off
  the plane's row (`MailboxPlane::purge_due`), which a server from before this drops when it writes: then a deletion counts from its own date again,
  until the "through" beside the disk has told the row once more.
- **The mark lies with the disk**, because the control store may itself be put back, from any time. It is the rest of the `.mbx` file, after the plane's
  id: when the copy was taken, its record, the restore's name (`restored_at`) and the image it is about, by inode and birth time.
  - **No boot before the steps are done.** A disk with a mark that isn't through, one that can't be read, or a row in a restore: the keeper, a wake, an
    upgrade, adoption and the server's start all refuse (`restore_mark::may_boot`). The state isn't written of its own: "being placed" becomes "in place, steps
    outstanding" by the very rename that places the image, so no crash lies between them.
  - Only the driver of the steps gets past it: `restored::boot_for_steps` boots the VM for that very restore, `restored::finish` ends it. The permit is in
    memory: after a restart of the server the VM is taken down and the steps begin anew. No option of an operator skips them. A server from before the mark refuses the disk.
  - The keeper repeats what a crash or an older control store left: it holds the row again, or finishes an end that had begun. Off, revoked and deleted planes
    aren't held up by it: deletion takes disk, mark and kept disks.
  - It is written before the image has its name. If another image lies there, placing was cut short and nothing boots: that is
    the disk from before, and the hold would cancel letters on it that nobody sent yet. The mark names that disk too. An image that is neither
    (the data directory was copied, so every file is a new one) may be the copy: it stays down until another restore.
  - **A file that can't be read just now says nothing.** Nothing starts on it, but the keeper doesn't stop what serves, and asks again at its next
    round. A file that was read and is damaged says no, and the plane fails. When the server starts, adoption doesn't tell the two apart: the VM
    is taken down, and the keeper starts it once the file can be read.
  - At the end of the hold `<vm id>.restored` says "through" and stays as long as the disk; then the row; then the mark goes. A store put
    back from the middle of the hold is told that it is over.
- **No nightly copy while it isn't through** (P0-MBX-RESTORE): not by the row nor by the mark, asked before the freeze and after. The status says `on-hold`, with
  the last copy as it was, and it is late two days after that one ([Mail disks](disk-backups-design.md#mail-disks)). While mailboxes are off or revoked
  nothing carries on a restore, so that lasts until they are on again. A mark left by a crash after the end holds up nothing: copy job and status ask the same
  (`restore_mark::in_between`).
  Once it is through there are copies again, even before the VM started anew without `hold_queue`: that is in the VM's image, not on its data disk.
- **Placing keeps every disk with mail**: the one that was here and the copy an upgrade made get another name before anything is marked. An unfinished upgrade
  isn't a reason to refuse, for its disk may be what is lost; its record goes, and the old layers come back.
  It runs with the server stopped, so no undo of an upgrade is under way.
  Kept disks count in the project's quota and the host's space as an upgrade's copy does (`jkbase_common::kept_mail_disks`). The operator gives one up by name:
  refused while the restore isn't through, while anything uses it, and if it is the live disk or the last there is.
- **A restore that was cut short** ends by a run to its end, or, if the disk from before was fit to serve when it began (`Mark::fit_before`), by `--give-up`: row
  first, then the mark, so nothing boots in between. The disk must be the very file the mark names as the one from before; in doubt it stays held. An
  upgrade whose version had passed its checks, but not yet in the row, ends there as done: its copy is among the kept disks.
- **Apps' disks don't wait for mail.** `restore-disk` without `--mail` looks at mailboxes in one place (`restore_disk::mail_left`), after its work and its
  exit code are settled, and that place can't fail. With `--mail`, what is wrong with one project is said of that one, and the others get their disks.
- **Rehearsed** on 2026-12-28, on a test machine with real microVMs (`tools/mail-rehearsal.sh`, `mail_vm/onbox/rehearsal.rs`).
  `restore-disk`, the keeper and the CLI were the real programs, as debug builds, the first two with one more feature of `reqwest`.
  The server was the test's own process around the product's code. The disk of a running mail VM was copied, checked by the keeper
  in a VM of its own, lost, and put back with `restore-disk`; the steps above were gone through, the server killed once among them. Then:
  - letters, a folder, an event and a contact were there, and an app password from before the copy still worked; one revoked after it didn't;
  - the letter that waited in the copy for the outside was on the owner's list and wasn't sent again, also not after a restart of the server;
  - until the steps were through both client ports said "later", what came in waited, nothing went out. A round of the copy job, run by the test
    in the hold, found a copy due and left the disk alone for the hold's sake, and no copy's snapshot was there; once the hold was over
    the same round went on to freezing the disk, where the test stops it;
  - a mailbox made after the copy was there again, without the letter it had got; one that was due to be purged could be undeleted, with its letter;
  - mail went in and out, and the next nightly copy was made.

  Two things were made to look older in the store, as nobody waits for them: the last copy's time, a day back, so that the next was due in
  the hold; and that deletion, 40 days back, so that its purge was overdue.

  From the start of `restore-disk` to a sign-in it took 134 s, 102 s of them `restore-disk`, for a nearly empty mailbox. That is the full run
  that passed, on commit `b2b9e742`, before `restore-disk --replace` could end a VM. With the hold's guard in the copy job taken out on
  purpose, a run failed at that round: a copy had begun in the hold.
- **`--mail --replace`, which needs no restart when the disk's file is still there,** is in the rehearsal as steps 7 and 8. All eight steps
  passed in one run on 2026-12-29, on commit `6bbb2673`, with a small disk:
  - 7: every byte of a second project's disk was written over from the host while its VM ran, which needs no mount. The command ended that VM
    and no other, kept that disk and placed the copy. From its start to a sign-in it took 117 s, 97 s of them the command;
  - 8: the server was killed during a nightly copy, then the disk's file was deleted. The runbook's look said stop, and the command refused
    both before and after the deletion, and changed nothing.

  Before the hold and in step 8 the times at which copies were sent were set a day back in the store: the owner's allowance for that day
  was used up, and step 8's copy would have been refused.
- **What those runs didn't show:**
  - the server as it is shipped: what `main.rs` starts, in which order and with what, isn't covered, as the test's process starts the copy
    job, the keeper of the VMs and the ports itself. The checks of senders and the delivery provider were stand-ins;
  - a machine that really restarts. The run deleted the disk's file, and `restore-disk` rightly refused while the dead VM's loop device still
    had it; the run let that go by hand (`losetup -d`). For a deleted disk the runbook says: save what is on it, then restart the machine.
    The dead VM's network device, cgroup and rules stayed as well;
  - a provider's own bucket: the copies were in a stand-in on the same machine;
  - a mailbox of real size, and how long that takes;
  - a mail program that had the mail before the loss: that the numbers below change wasn't looked at, nor what a client does then;
  - at which side of the cancelling the server was killed: only that the letter was on the list by then;
  - the same copy restored twice.
- **IMAP clients cache by number.** A restored mailbox would hand out numbers the client already used for other
  messages, and the client would show the wrong ones or none. The restore must change every folder's `UIDVALIDITY`
  before the gate opens. Stalwart draws it at random once per folder and keeps it [R], so this is a small
  command in the fork. It can be repeated after a crash; the gate waits for its end.
  QRESYNC and CONDSTORE need nothing more: Stalwart ignores a client's `MODSEQ` when its `UIDVALIDITY` differs
  (`imap/src/op/select.rs:172`) [R], and the client must then drop its cache (RFC 7162).
- **CalDAV and CardDAV clients sync by counter.** A client whose counter is ahead of the restored one is told "no changes"
  (`dav/src/common/propfind/get.rs:119`) [R]. Moving the counters alone doesn't help: the server's position is the *last log entry*
  (`store/src/query/log.rs:288`), not the counter, and after the next write the client would get that one change and never what the
  restore took back. So the same command, in one write per account:
  - picks `T`, the larger of the counter + 1 and **the host's clock in microseconds**. Above every number given out, as nobody makes a change per
    microsecond, and above the `T` of an earlier restore of the same copy, which "counter plus a lot" wouldn't be;
  - sets every change counter to `T`, and writes **an empty log entry at `T`** for each collection. That is Stalwart's own mark for "the log is
    cut here" (`common/src/storage/transaction.rs:218`), for the same nine collections, calendar inbox and outbox included, also
    where the log is empty.

  | The client's token [all R] | Answer |
  |---|---|
  | A plain one, below or above the copy's last entry | The range up to the server's position holds the mark, so `403 valid-sync-token` (`get.rs:139`): full sync. At once, since the mark *is* the last entry, and after any later write |
  | In the middle of paging, changes or first sync | Either the same `403`, or the pages end in a token below `T`, and the next sync gets the `403` |
  | Made after the restore: `T` or higher | Normal; the mark itself is outside the range |

  Clients that compare `getctag` see a new one, as it is the same number. Not chosen: an epoch in the token. Stalwart takes a token it can't
  parse as a first sync, not an error (`dav/src/common/mod.rs:310`) [R], so the client never hears what is gone. That real clients do a
  full sync on the `403`, and drop what the server no longer has, is [A: PR 13, with §12's clients].
- **App passwords revoked since the copy come back with it.** Before the gate opens the host lists them and destroys each whose
  tag it doesn't hold as active. Then mailboxes and their states, the same way.
- **App passwords made since the copy are gone**, and can't be made again: jkbase never had the secret. A tag the host holds as active and the VM
  lacks is marked `lost`. The admin gets the list of devices that must be set up anew, with a setup link for each mailbox.
- **What waits in the copy's queue for outside addresses is cancelled**, listed for the admin first: it was sent long ago. Recipients inside the
  project stay, as that mail may not have reached its mailbox yet. The gate on `:587` stays closed until then. Built as
  `cancel_outside` in `jkbase-mail-admin` (`queue.rs`). On the real program:
  - Inside is an address or alias of a mailbox the project has, suspended and deleted ones included. **An address on the project's domain that no
    mailbox has counts as outside:** nobody waits for it, and trying it would send the writer a failure notice.
  - Taking a recipient out marks it as failed. If nobody is left to deliver to, the letter goes with it and nobody is told. **If the letter stays,
    its writer gets a failure notice** at its next turn. So where one of ours still waits, the outside recipients are *parked*: next try, next notice
    and end are put at the year 2200 or after, at dates that name the restore. So what an earlier restore parked, and the copy still has, is listed for
    the new one too. `clear_parked` removes the letter once ours has it, at any time after the restore: beside the keeper's steps, which don't
    wait for a VM that draws it out.
  - The program can be asked for letters by date only, and has one date for all of a letter's recipients on the project's domain: a parked one without a
    mailbox is hidden by ours. So `clear_parked` says 0 only after reading the whole queue.
  - A queue can be longer than its limit, as failure and delay notices don't count in it. So it is gone through in portions of 100 letters: list one,
    on disk, then cancel it, and only when it is gone the next. After a kill the next run goes on there. 100,000 letters fit in the hour a run may
    take if a call takes 40 ms on average (under 90,000 calls). It is read by spans of dates, so what stays isn't read again for what goes. A VM that lies, or whose queue never ends, gets an error by then.
  - The project's list has the first 200 letters (16 KiB) with writer, when it was queued and when cancelled, and 10 of the addresses each; the rest are counted. No subject: that is the
    writer's own.
  - **Sending must be held back from the program's start.** Its queue begins to work a second after that: a letter past its three days fails and
    its writer is told, before the host could ask anything. A role without `outboundMta` (`x:ClusterRole`, named by `STALWART_ROLE`) holds
    everything, and the queue can be read and changed meanwhile. The settings have it from version 5 (`queue-held`), and the agent starts the
    server in it while the host's facts say `hold_queue`: for as long as the plane's row has a restore that isn't through. That is a fact of
    its own, as `restored_at` stays.
  - **The hold ends with a start of the VM**, with an image that doesn't say `hold_queue`: the keeper sees other facts and does it. Not chosen: a
    call to the running agent. It would be a second way to say the same, to be repeated after every crash, and the program reads its role only
    at its start. That start never waits for room to grow the disk: without room it is on the disk as it is.
  - **What can't hold isn't started.** The agent refuses a layer whose settings lack the role: the program would log an error and send. An
    agent from before the hold would read past an unknown fact, so the facts of a hold are in a file of another name (`_mailbox-held.json`): it finds
    none, and starts no mail server. The plane fails after the wait, and the operator installs the base image. A VM that isn't held has
    `_mailbox.json` as ever, for any agent. Not chosen: only looking for `queue_held` in the health answer, which is there once the queue has
    worked for a while, and again at every retry; it stays as a second line. It says how the server was started. One that can't
    read its roles at that very moment logs so and sends, and has no way to be asked; for what goes outside there is still the relay, which refuses in a hold.
  - **A host that is rolled back in a hold** to a version from before it can't read the facts of a held image either: it leaves a VM that runs
    as it is, held, and fails to boot one that is down. That is so only once the held image is written. Between the row's hold and that, the
    image still has the facts of before, and such a host would boot the restored disk to send. So the driver writes the held image before
    the plane can boot at all.
  - **Only the queue is held.** The server's other tasks run, and an invitation among them queues a letter of the copy's time. So the cancelling
    is done again right before the end of the hold, until it finds nothing. Not chosen: holding the tasks too. They would run after the
    release, when nobody cancels any more.
  - **That second pass can't hit a letter somebody wrote in the hold, as nobody can hand one in.** The host refuses, by the plane's row and whatever
    the VM says: it is `starting`, and the store writes no `on` before the hold is through. So nothing has to be told apart by times the
    VM names. What is there is the copy's, or made by the server from the copy's calendar tasks. Each way in, and its test:

    | Way in | Refused by | Test |
    |---|---|---|
    | IMAP, submission, calendars and contacts | `Backend::find` (`boot/mailbox_ports.rs`) | `hold_tests.rs` |
    | A connection accepted just before the hold | `Backend::wake` and `running`, asked again before it is handed on | `hold_tests.rs`, and `mail_ports`' own |
    | Letters from the edge, notices, probes, the host's calls | `is_on`, `wants_probe`, and `Door`, before and after it connects | `hold_tests.rs` |
    | New app passwords, setup links, exports | the store and `Reconciler::password` | `hold_tests.rs`, `export_tests.rs` |
    | JMAP | never passed on from outside | `jkbase-proxy/tests/mail_dav` |
    | The project's app, other VMs | the fence of the mail VM's slot | `tap/mail_fence_tests.rs` |

    Automatic replies need a delivery, and there is none in a hold; forwarding is off (§6.5). A start of the VM
    changes nothing in the row.

    **No session from before the restore lives on in the hold.** `boot` ends every session of the VM first, then the VM itself, with proof
    (`hold_tests.rs`). And a session is one connection to one VM: when that ends, by the cut or with the VM, the client's ends too, is never
    connected to the VM that comes after, and what the client still sends is lost with it (`jkbase-proxy/tests/mail_ports`). Placing the copy
    needs the server stopped besides, and its sessions end with it.
  - **What the driver has to keep to:** it calls the VM only while the plane is `starting`, by a door of its own that asks for that; cancels a last time;
    then `mail_restore_through`; and never cancels after it, as people write again from then on. The store lists nothing for a plane that is
    through, and what can't be listed isn't cancelled.
  - **Letters to our own mailboxes get three days from the end of the hold** if they have less (`renew_inside`, after the cancelling and before
    the end): a letter's time counts from the day it was written, and would have run out in the copy or in the hold. The notice that a letter is
    late moves as far: the program sends it before it tries the letter, so any that is older than a day would bring its writer one. Whose writer
    has had the last notice gets no other. It goes through the queue as the cancelling does, whatever its length, and only through what is due
    within the three days: the parked are not in it.
- **Not covered:** a copy written by a newer mail server than the installed one isn't detected: the older program is started on it. Compare the
  layer versions before going back to an old layer. Letters the VM hides from the host's questions are neither cancelled nor listed; the relay refuses
  them during the hold only. The list is the VM's word.
- *One mailbox:* start the copy in a throwaway mail VM, export (§8.5) and import into a folder `Restored`. After
  the first release; until then an operator does it by hand.

**Before real mail is accepted** (anyone's but the test mailbox): the copy job and the keeper's check cover `.mail`;
one mailbox project has been restored on another machine, from the off-site copy alone, and read by a desktop client;
the power-loss test passes; rhypedb has block checksums (rhypedb #135), so that damage on a disk is noticed before it
reaches every copy.

## 8. Control and setup

### 8.1 What the host stores

Two tables in the control store, bound to the project's owner like the approval, so a re-used project name inherits nothing.

- `mailbox_plane`: `mbx_id`, state (`off`, `starting`, `on`, `upgrading`, `revoked`, `failed`), layer, settings version,
  reserved memory, why it failed, whether it may have a VM on the host, and the management secret, which no
  answer or log shows. The disk's size is computed from the mailboxes. `off` is the owner's doing, `revoked` an operator's (§8.7).
  Of the last restore of its disk (§7): its name and time, when the copy was taken, whether it is through, the letters cancelled, the mailboxes made
  again, the last failure of the steps, and who dropped the queue. The disk's own mark outranks it.
- `mailboxes`: a random id of the host's own, never used twice (§5.4), domain, local part, aliases, quota, last known use, state (`active`, `suspended`, `deleted` + date), the last
  deletion undone (the account in the VM is marked with it: `docs/mail-vm.md`), its id in the VM, and for each app password its **tag** (§4.4), name and state (`active`, `revoked`, `lost`: §7). Never its number, which
  is used again, nor a secret.
- Beside them, the list of needs (§3.1).

**The host's table is the truth and the VM follows.** A change is written there first; a reconciler brings the VM into
line, and the API says `pending` until it has. Creating a password is the exception, since its answer is the secret: it
needs the VM awake: the call wakes it, and fails if that doesn't work.

**Taking a way in away doesn't wait for the VM either:** the same write shuts the project's client ports, and they open once
the VM has it and the sessions are cut (`docs/mail-vm.md`).

### 8.2 What the host may ask Stalwart

This list is a Rust enum in `jkbase-mail-admin`. No API, CLI or console call carries a method name, a filter or an object
through to the VM.

| Operation | Stalwart call |
|---|---|
| Add, remove a domain | `x:Domain/set` create, destroy |
| Create a mailbox (no primary password: only app passwords sign in) | `x:Account/set` create |
| Set name, aliases, quota | `x:Account/set` update, those fields only |
| Suspend, resume | `x:Account/set`: the `authenticate` permission |
| Purge a mailbox, 30 days after its deletion | `x:Account/set` destroy |
| Create, list, revoke an app password | `x:AppPassword/set`, `/get` without the secret |
| Use per mailbox, counts | `x:Account/get`: `usedDiskQuota` |
| Queue length, oldest entry, recipients | `x:QueuedMessage/query`, `/get`: no contents |
| List queued mail to outside addresses, only after a restore with the gate closed | `x:QueuedMessage/query`, `/get`: envelope and dates, no contents |
| Cancel it (§7) | `x:QueuedMessage/set` update, taking out those recipients, or putting off their next try, notice and end for good |
| Give letters to the project's own mailboxes more time, at the end of the hold (§7) | `x:QueuedMessage/set` update of their end and next notice |
| Read back and delete the host's probe (§3.6, §5.4) | `Email/query`, `/get`, `/set` destroy, for the internal mailbox's id only |
| Make an export's password: reads letters, folders, calendars and contacts, from the host's address, for an hour (§8.5) | `x:AppPassword/set` create |
| Read a mailbox for its export, signed in as the mailbox with that password, never as the host | `Mailbox/query`, `/get`, `Email/query`, `/get`, and the download of a letter; CalDAV and CardDAV `PROPFIND`, `REPORT sync-collection`, `GET` |
| Holiday reply (later) | `VacationResponse/set` |
| Apply settings (first boot, new version) | from the layer's file, by the agent, on loopback |

- **There is no weaker management credential in Stalwart that would do** [R]: this one can read all of the project's
  mail. It is random per VM, held only in the control store and the metadata image, tied to the host's address, and
  replaced on every upgrade. The public proxy never passes the path it works on (§4.5).
- Answers come from a VM we don't trust: at most 1 MiB, 10 s (an export's 30 s), parsed into fixed types, never shown raw. A
  letter, event or contact in an export is passed on unread, with the length it was announced with.
- **Stalwart's own admin page is reachable by nobody**: the web admin isn't in the layer. This narrows §12.5, which
  left it to jkbase admins. Debugging uses the list above and the VM's log.

### 8.3 API, CLI, console

All under the project's usual authorisation; "admin" is the project's. With the operator's token (`--as-operator`) a jkbase admin
can also do `GET`, `POST plane`, `GET`, `POST mailboxes` and `PATCH mailboxes/{addr}` (not `suspended`) for a project of another
owner, to set it up ([mail-vm.md](mail-vm.md#setting-mail-up-for-a-customer)); none of the project admin's
other rows.

| API (`/projects/{id}/mail/…`) | CLI (`jkbase mail …`) | Who |
|---|---|---|
| `POST plane` · `GET plane` | `mailboxes enable`, `status` | admin of an approved project; until the platform's first mailbox `POST` takes the operator's token too (`--as-operator`) |
| `POST plane/disable` | `mailboxes disable` | admin: switches off, deletes nothing (§8.7) |
| `DELETE plane` (`confirm`: the project's name) | `mailboxes delete` | admin, only while off: deletes all mail for good (§8.7) |
| `DELETE /projects/{id}?delete_mailboxes=true` | `project delete <name> [--delete-mailboxes]` | admin: without the parameter a project that has mailboxes is refused (§8.7) |
| `GET`, `POST mailboxes` | `mailbox list`, `add <address> [--quota 2G]` | admin |
| `PATCH`, `DELETE mailboxes/{addr}` · `POST …/restore` | `mailbox set`, `suspend`, `rm`, `undelete` | admin |
| `GET`, `POST`, `DELETE mailboxes/{addr}/passwords` | `mailbox password add <address> --name <name>`, `list <address>`, `rm <address> <tag>` | admin |
| `GET`, `POST`, `DELETE mailboxes/{addr}/setup-link` | `mailbox invite <address> [--cancel]`; an open one is shown by `password list` | admin |
| `GET`, `POST mailboxes/{addr}/export` | `mailbox export <address> --bucket <bucket>`; without a bucket, the state of the last one | admin |
| `GET held?mailbox=&after=&limit=` · `POST held/deliver`, `held/delete` (ids) | `mailbox held list [<address>]`, `deliver`, `rm` (ids, or `--all <address>`) | admin |
| `GET client-settings` | `mailbox settings` | admin |
| `GET`, `POST server-names` · `DELETE server-names/{name}?release=` · `POST server-names/{name}/check` | `mailboxes server-name list`, `set <name>`, `rm <name> [--release]`, `check <name>` | admin: readable names (§4.1), the DNS record each needs, and its state |
| `GET restore` | `mailboxes restored` | admin: what the last restore did (§7) |
| `GET /admin/mail/planes/{id}/restore` · `POST …/restore/drop-queue` (`restored_at`) | `mail admin restored <project>`, `drop-restored-queue <project>` | jkbase admin, by token |
| `/admin/mail/planes` …, `/admin/mail/budget` | `mail admin planes`, `limits`, `upgrade`, `platform-domain`, `grant-platform-domain`, `withdraw-platform-domain` | jkbase admin, by token |

**Every change is recorded** (who, what, when; never a secret). An admin can make a password for any mailbox in the
project, and so read it. That is inherent in "the project's admins manage mailboxes", so the mailbox's owner gets a
message in their inbox whenever a password is made.

The console gets a **Mail** section per project (`sites/console/js/`: `shell.js`, `project.js`, a view and an API
module). In order: approval state and a request button; domains with each DNS record, its live status and a copy
button; mailboxes with use, quota, aliases, devices, held mail, invite, suspend, delete; sending (caps, use, recent failures);
client settings; backups (last good copy); Phase 1's settings. A project not approved sees only the first.

Built (PR 11), with these differences. Held mail is one list, not inside each mailbox. A DNS record's status shows
after "Check records". A project whose approval was revoked also sees what is held, and can delete it.

Not in the console yet: the last good backup and the blocked sign-ins (§4.3), because no API gives them; and the
operator's approval, limits and upgrade, because the operator's token is kept out of browsers (they stay in
`jkbase mail`). A project's members see the results: the approval's state, the mailbox and sending limits, and
that an upgrade is running.

**Approval** is MB2's row, unchanged. **Revoke** stops everything and deletes nothing: new mail gets `550`, client
sessions are cut, submissions refused, the VM is stopped, disk and copies stay. Approving again starts nothing: the project's
admin switches mailboxes on (`mailboxes enable`), and one that had switched them off finds them off. A jkbase
admin can still export for a revoked customer. What the project's own admins can do is in §8.7.

### 8.4 The source offer (AGPL §13)

Everyone who uses the service over the network is offered the source of the running version:

- **IMAP:** the greeting and the `ID` answer are fixed text in Stalwart [M]. One small change in the fork makes both name
  the source URL.
- **SMTP:** the VM's greeting is a setting (465); the host's own, before TLS (587), says the same.
- **HTTP:** a `Link: <…>; rel="source"` header on DAV answers.
- The setup page, the automatic-setup answers' documentation link, and the console's Mail pages.

The URL leads to the running version's release in a public repository (Joe, 2026-12-29;
[mail-layer.md](mail-layer.md), "Publish the source"). Each has an archive by fork commit, which the layer names: our source with every dependency's, and the build
instructions. rhypedb is MIT or Apache-2.0, so linking it is fine. **Files under Stalwart's enterprise licence alone (77
[M]), and the parts of other files marked so, are left out**, and the bake builds *from the archive*, which proves it is complete without them. An old archive stays
as long as a VM runs its layer. Until a layer's source
is published, any mailbox user gets it on request, free (Joe, 2026-12-30: publishing isn't a condition for customers), and the server
starts it only on the offer to do so, to one project or to all ([mail-vm.md](mail-vm.md#the-address-of-the-source)). The fork's own history is never published: upstream's
has files under the enterprise licence alone.

### 8.5 Export

`mailbox export` starts a job in the server. It makes a 1-hour, read-only app password and reads the mailbox over the VM's
JMAP: messages byte for byte as `.eml` in folders, with flags in a small JSON file; and over CalDAV and CardDAV its own
calendars as `.ics` and contacts as `.vcf`. The archive goes to the project's own bucket. The host copies bodies without parsing them. IMAP
tools work too, at any time, which is why it isn't a condition for the first release; the job is.

### 8.6 DNS for a customer's domain

As in Phase 1, checked by the console, plus the last four rows. `D` is the domain.

| Record | Value | Needed |
|---|---|---|
| `D MX 10` | `mx.<platform>` | to receive |
| `jk1._domainkey.D`, `jk2._domainkey.D` CNAME | `jk1.<dom_id>.dkim.<suffix>`, `jk2.…` | to send |
| `bounce.D` CNAME | `<dom_id>.bounce.<suffix>` | to send |
| `_dmarc.D` TXT | `v=DMARC1; p=none` | recommended |
| `_imaps._tcp.D`, `_submissions._tcp.D` SRV | `0 1 993` / `0 1 465 <mbx_id>.mail.<platform>` | automatic setup |
| `_caldavs._tcp.D`, `_carddavs._tcp.D` SRV | `0 1 443 <mbx_id>.mail.<platform>` | automatic setup |
| `_autodiscover._tcp.D` SRV | `0 1 443 autodiscover.<platform>` | Outlook |
| `mail.D` (or another label) CNAME | `<mbx_id>.mail.<platform>` | a readable server name (§4.1) |

Once the readable name works, the four SRV records are shown with it. Ones that still say the random name are as good, and pass the check.

No SPF at the apex: the envelope sender is `bounce.D`. **The MX is the last record to change**, and the console says so:
until the mailboxes exist, moving it bounces the customer's mail.

- **Thunderbird** also asks the domain of the MX host for settings, sending the address along [R], so `autoconfig.<platform>`
  can answer for every customer with no record of theirs [A: with the real client].
- **Outlook** posts its question to `autodiscover.<platform>`, where the SRV record sends it. The body is at most 8 KiB, and one
  with a document type is refused, so there is no entity to expand or fetch.
- **Apple Mail** uses none of this for mail. The setup page's profile covers mail, calendars and contacts at once. It isn't signed
  and holds no password: the device asks.
- **All three answers are the domain's:** the same whether or not the address is a mailbox, which isn't looked up. Only a verified
  domain gets one, as its public DNS says already that jkbase has its mail. The answer names the domain's own server name, or
  the project's random one, by which domains of one project can be told to belong together, as by their SRV records. No VM is asked or woken.
- **Of the two hosts one path each is there** (`mail_setup.rs` in jkbase-proxy), answered by the control API
  (`api/mail_client_setup.rs`): 60 questions a minute per address, all three kinds together. Customers' own `autoconfig.D` and
  `/.well-known/autoconfig` stay theirs.
- **The SRV records are checked** by `mail domain verify`, through the same resolver as the others and under its limit per customer.
  They never decide whether a domain is verified, and nothing an answer names is looked up or connected to.
- **Reserved labels** (`RESERVED_LABELS`, `store/domains.rs`), so that no new project or site gets the host name: what mail needs
  (`autoconfig`, `autodiscover`, `imap`, `smtp`, `pop`, `pop3`, `bounce`, `source`, `webmail`, `mta-sts`, `openpgpkey`) and what looks official
  (`postmaster`, `abuse`, `admin`, `administrator`, `hostmaster`, `webmaster`, `security`, `root`, `support`, `billing`, `noreply`, `no-reply`,
  `mailer-daemon`). Who has one keeps it, so the operator checks the names in use before giving one a DNS record of its own.

### 8.7 The ways back out

A project keeps its website and its mail side by side, so mail has to be able to go without the website. Two steps, both the
project admin's (`store/mailbox_off.rs`, `api/mailbox_off.rs`). Neither needs the approval, and both work with the
server's own switch for mailboxes off: they only take away.

**1. Switch off** (`mailboxes disable`) **deletes nothing.** To the plane it is what a revoke does, through the same code, so there is one way
to take a mail VM down:

- Client sessions are cut at once and new ones refused. The VM is stopped, and its memory is given back once it is proven dead.
- New mail to a mailbox gets `451`, so its senders' servers keep it and try again, most of them for some days, and then tell the sender. A
  short pause loses nothing; that is why it isn't the revoke's `550`. Letters accepted before wait in the host's spool.
- New submissions are refused. A letter the host had accepted for sending still goes.
- Nightly copies go on, as for a VM that sleeps. An unfinished upgrade is undone, and an unfinished restore waits (§7). An export that runs ends as failed.
- Mailboxes, passwords, limits and the change log stay. `mailboxes enable` starts the same VM from the same disk. It reserves the
  memory anew, so on a full host it can be refused until there is room.
- Switched off twice is switched off once. A plane that is `revoked` stays `revoked`, and one that is off becomes `revoked` by a revoke. No approval starts either.

**2. Delete the mail** (`mailboxes delete`), only from `off` or `revoked` and with the project's name typed. In one transaction go the
mailboxes, their passwords, the letters held for them, those of theirs accepted for sending that haven't gone yet, and their log, and the plane is put on record as deleted. The keeper then removes the VM
and the mail disk, as it does after a project's deletion, and asks again each round until they are gone: a crash in between loses
nothing, and no disk is deleted that the store doesn't name. Enabled again, the project gets new, empty
mailboxes under another `mbx_id`, whose VM waits until the old one's files are gone. That works for 10 deletions within
60 days: each leaves a record for that long, which every start of a mail VM reads. After that enabling is refused, with the date from
which it works again; deleting, and switching off and on, never are.

What stays: the project, its website, deployments, database and app disk; its mail domains with their keys, app mail and `[mail.inbound]`; the approval; the
platform's domain, if it was granted (§9); how many mailboxes an operator lets it have; a pause of its sending. The copies made so far follow
their own clock, about 30 days, as after a project's deletion ([disk-backups-design.md](disk-backups-design.md)).

**Deleting a project that has mailboxes** wants a word about them. Without `delete_mailboxes=true` the API answers `409` with
`code: "has_mailboxes"` and how many there are, and deletes nothing. A mailbox deleted less than 30 days ago counts, as it can still be brought back, and
so do rows that can't be read. The question is asked in the transaction that deletes the project, so none made
meanwhile goes unasked. The CLI then has the project's name typed (`--force` doesn't stand in for that, `--delete-mailboxes` does), and the console asks a second time. A CLI from before
this prints the refusal, which says what to do.

**Neither takes back a need** (§3.1). `mailboxes` and `platform-mail-domain` stay on the list also when the last mailbox of the platform is gone, so no build
without them starts on this machine again.

## 9. The first mailbox: `joe.leaver@jkbase.app`

A test, on the real path. Nothing is forwarded.

`add_mail_domain` (`api/mail.rs:203`) refuses the platform's domain and everything under it, and must keep doing so: whoever
has mail there can write as the platform. The apex also can't be a custom domain, so it can't be verified the usual way.
The exception:

- **Its own call**, `POST /admin/mail/platform-domain {project}`, with the admin token (`api/mail_platform_domain.rs`,
  `store/mail_platform_domain.rs`). The ordinary one still refuses, so no customer input reaches this code. `GET` shows who has it and its
  records; `DELETE …/{project}` takes it back and destroys its keys. Each grant and withdrawal is a warning in the server's log and, if the
  project has mailboxes, an entry in their log.
- **One row, holding one project: the `DOMAINS` row of `<platform>` itself**, which nothing else writes, with a new kind, `PlatformMail`. A second
  project is refused until the first grant is withdrawn. The row names project *and* owner and dies with either; the mail domain's
  row also names the project's `generation`, so a project deleted and made again under its name doesn't have it. `binding_in`
  (`store/mail_domains.rs`) answers `Platform` for it, apart from the `Bound` of a customer's domain: what is for apps asks `app_bound_in`, which takes
  `Bound` alone. It never routes. The sweep asks `binding_in` directly and keeps it, waiting for its records however long.
- **An owner can't remove it.** Two ordinary calls would: removing a domain, which takes the row and the keys, and removing a mail domain,
  which takes the keys and leaves the row. Both refuse the platform's domain, **in the API handler and not in the store**:
  deleting the project goes through the store (`delete_all_mail_domains`) and must still take both. No listing of domains shows it, so neither does the domain cache, or a stale entry could bring a withdrawn grant back at boot as an ordinary
  domain that routes.
- **Why that table:** with no row there, an older server's sweep finds the domain unbound and deletes it with its keys. A row of a kind it doesn't
  know it calls `Indeterminate` and keeps [R], so the keys survive even where the check of §3.1 was got round. It would still take the
  records out of DNS until the newer build is back, which is why the grant is a need (`platform-mail-domain`) as well.
- **Apex only.** Sending checks elsewhere allow subdomains of a mail domain (`mail/policy.rs`); for this one the address's
  domain must equal the apex. Otherwise the project could write as any customer's `<name>.<platform>`.
- **Mailboxes only.** `[mail.inbound]` never matches it, so no app, and no catch-all, receives platform mail.
- **`personal` only.** App VMs and the send API are refused for it, and the provisioner doesn't let an app stream's SES tenant use it.
- `admin`, `administrator`, `hostmaster`, `webmaster`, `postmaster`, `abuse`, `security`: only by jkbase admin, as mailbox or alias. Certificate
  authorities take mail to the first five as proof of owning the domain. The ordinary mailbox calls give them when the admin token comes along
  (`mailbox set --as-operator`). `postmaster` and `abuse` aren't handed out or moved by themselves there, as they are on a customer's domain (§5.2).
  This goes by the domain's name and not by the grant, so a grant taken back opens nothing.
- `bounce` is a reserved label, and must be before `bounce.jkbase.app` exists.

**Records.** Approved and created on 2026-12-24: `mail.jkbase.app`. **None of the others is approved or created**: Joe gets them again with their
final values. Other names get the platform's wildcard address, except those
below `mail.jkbase.app`, which don't exist until `*.mail.jkbase.app` does.

| Name | Type | Value |
|---|---|---|
| `jkbase.app` | MX | `10 mx.jkbase.app` |
| `mx.jkbase.app` | A | the server's address: the record of the activation runbook, step 5 |
| `jk1._domainkey.jkbase.app` | CNAME | `jk1.<dom_id>.dkim.<suffix>` |
| `jk2._domainkey.jkbase.app` | CNAME | `jk2.<dom_id>.dkim.<suffix>` |
| `bounce.jkbase.app` | CNAME | `<dom_id>.bounce.<suffix>` |
| `_dmarc.jkbase.app` | TXT | `v=DMARC1; p=none; sp=none` |
| **`mail.jkbase.app`** | A | the server's address. **Created 2026-12-24** |
| `*.mail.jkbase.app` | A | the server's address |
| `_imaps._tcp`, `_submissions._tcp`, `_caldavs._tcp`, `_carddavs._tcp` `.jkbase.app` | SRV | as in §8.6; optional |

Why `mail.jkbase.app` came first: until then it answered only through the wildcard `*.jkbase.app`. By the DNS standard (RFC 4592) a wildcard
stops covering a name once any other exists below it, and the send API and unsubscribe pages there would go dark. The certificate's
`_acme-challenge.mail` record is such a name. Cloudflare doesn't follow this today: `m.jkbase.app` has names below it and still answers through the
wildcard [M, 2026-12-24]. We don't build on that, and other installations use other providers. The server refuses to ask for the certificate until `mail.<platform>` has an address of its own. **A lookup can't tell**, since
the wildcard answers it too: the server asks the DNS provider's API for an `A` or `AAAA` record of exactly that name, with the token that
writes the challenge. No such record, no answer, or a provider that can't list: no certificate.

`<suffix>` is the runbook's choice, and `<dom_id>` exists once the domain is added; the command prints the finished list. By hand,
because our DNS writer refuses the apex by design. `sp=none` matters: without it a later, stricter policy would
fall on every customer's subdomain. `_acme-challenge.mail.jkbase.app` appears and goes by itself at each certificate
renewal.

**`imap.jkbase.app` and `smtp.jkbase.app` need no record:** `*.jkbase.app` answers for them, and its certificate covers them. They must get none
below them either, or the wildcard stops answering. New projects can't have the labels (`RESERVED_LABELS`). One from before that would keep its
website until the names are set (§4.1); from then on, until they are given up, the platform answers there before any project. The mail ports
never went by project names. Once they are set, the SRV records are `_imaps._tcp` `0 1 993 imap.jkbase.app`, `_submissions._tcp`
`0 1 465 smtp.jkbase.app`, `_caldavs._tcp` and `_carddavs._tcp` `0 1 443 imap.jkbase.app`.

**The zone already holds another service's mail records**, under `m.jkbase.app`: `resend._domainkey.m`, `send.m` and `rsend.m`. They stay as they are.
Nothing above uses these names. Should the runbook choose `m.jkbase.app` as `<suffix>`, our DNS writer still can't touch them: it lists,
changes and deletes only the shapes in `MailDnsGuard::classify` (`mail/dns.rs`), and none of the three has one.

It depends on Phase 1 being switched on (the activation runbook), sending in particular.

## 10. Limits, metering, pricing inputs

| Limit | Default | Raised by |
|---|---|---|
| Mailboxes per project | 10 | jkbase admin |
| Aliases per mailbox | 20 | – |
| Quota per mailbox | 2 GiB, 512 MiB to 50 GiB | project admin, within the storage quota |
| App passwords per mailbox | 10 | – |
| Mail domains per project | 5 (Phase 1) | jkbase admin |
| Message size | 25 MiB each way | – |
| Mail received per project and day | 2,000 (Phase 1) | jkbase admin |
| Mail received per mailbox and day, apart from the above | 5,000 | code (`MAILBOX_RECEIVED_PER_DAY`) |
| Recipients per project and day, `personal`: a count and a warm-up of its own, from its first message | 200, then as Phase 1 | jkbase admin (one ceiling, applied to each count) |

Metered, on the existing hourly buckets: VM memory-hours, bytes in use, copies' bytes, recipients sent to, traffic on the
client ports.

What a project costs us:

| Item | Cost |
|---|---|
| Memory | 512 MiB **reserved all the time**. The dominant part, and the same for 1 mailbox or 10 |
| Off-site copies | about $0.14 per GB in use a month |
| Sending (SES) | $0.10 per 1,000 recipients, and $0.12 per GB of attachments [A: check at pricing] |
| Disk | bytes in use |

So the price should be a fixed sum per project with a few mailboxes included, plus storage, and not a price per mailbox:
one per mailbox would lose money on small projects.

## 11. Threat model

Every customer is hostile. A customer can't normally run code in their mail VM, but Stalwart parses anything the internet
sends it, so assume **the VM is theirs, or an attacker's**.

- **P0-MBX-1** A mail VM can open connections to `172.16.0.1:587` and nothing else: no internet, no DNS, no other VM, no
  metadata address, no other host port. The rule is keyed to its address and tap, and made and removed with the
  allocation, so a re-used address never inherits it, nor the lack of it.
- **P0-MBX-2** It can send only as addresses in the host's mailbox list, for its own project, on `personal`, within the
  host's caps.
- **P0-MBX-3** Nothing it reports changes anything outside its own project. Its answers are bounded and typed.
- **P0-MBX-4** A client reaches only the project its TLS name belongs to. No name, no connection. The id is never re-used. A readable
  name that ever pointed here never passes to another project by itself while the mail it was used with exists (§4.1). (Until readable names came,
  the rule was that no name is ever re-used; a customer's domain can change hands, so that can't hold for them.)
- **P0-MBX-5** Management is reachable only from the host, by the fixed list. No public path leads to `/jmap`.
- **P0-MBX-6** jkbase never answers `250` for mail to a mailbox that doesn't exist, is full, or belongs to a project whose mail
  is off; and never drops what it did accept without the project's admin having been told twice (§5.4), unless they deleted the mailbox or project.
- **P0-MBX-7** Message contents and passwords never appear in logs, records of changes, or error texts.
- **P0-MBX-8** The host never mounts a mail disk or parses a message body outside the sandboxed edge.
- **P0-MBX-9** Mail as `@<platform>` belongs to one project, granted by a jkbase admin, at the apex only.
- **P0-MBX-10** No customer mailbox exists before a restore of `.mail` has been rehearsed from the off-site copy.

| Attack | Answer |
|---|---|
| Stalwart bug gives code execution | Its own VM, jailed and capped; the project's own mail is exposed, nothing else; P0-MBX-1 to 3 |
| VM claims its mailboxes are empty, or full | It harms its own project; the host's caps and disk size hold |
| VM opens thousands of sends | Host caps per project; its own SES tenant |
| Password guessing | Random secrets; connection limits; a cooldown per IP and project |
| Locking others out on purpose | No account lockout; the VM's reports stay within its project |
| Stolen phone | Revoke one app password; it can't have made another |
| Smuggling past the proxy to `/jmap` | Allowlist on the raw path; ambiguous encodings refused |
| Deleted project's name taken over | Clients use `mbx_id`; tables bound to the owner |
| A domain changes hands, old mail programs still use its server name | It leads nowhere, before a password is sent; the new project can't set it unless the old one releases it, or its mail is gone (§4.1) |
| Certificate orders burned with bad DNS | None before the name's addresses are ours; the owner's budget |
| Customer writes as the platform | §9; reserved labels |
| Forged "passed DMARC" header | Every such header removed at the edge |
| One mailbox's stuck mail blocks its colleagues | Only the host's own probe can shut a project; a quarter of the spool per mailbox (§5.4) |
| Mail bomb fills the disk | Quota at `RCPT`; disk sized above the sum of quotas; daily cap on received mail |
| A tenant fills the host's memory | Reserved when enabled, against a budget |
| Reputation ruined by a hacked mailbox | Caps, gate on `personal` alone, revoke |
| jkbase admin token stolen | Out of scope here, but `grant-platform-domain` is recorded and warns in the server's log |

## 12. Tests

Per PR, no VM: unit and store tests; the host's TLS, PROXY and 587 code against a scripted backend, with fuzzing of the 587
prologue and the path test; the allowlist (every other method refused); the stream's rules on recorded SES events; the start check
against a build with every name, one missing, and one that doesn't know the flag, run under the edge's real unit settings.

**Stalwart as a plain process**, cheap enough for each layer bake: the script that produced §2. Settings applied twice give
one result; after a restart no default object is back; every forbidden call from an app password is refused.

**Anything with a VM or container, however small, and any load run over a minute or two, runs on the test laptop**,
never on a workstation or production, one at a time, cleaned up after. Only for what a process can't show:

| Test | Question |
|---|---|
| Boot, wake, hibernate with 1 and 100 clients | Real memory and times; does IDLE survive; do timed jobs catch up |
| Limits and fence | Each cap holds; each forbidden destination is refused, also after its address is re-used |
| **Power loss**: cut the VM's disk at random write points under load (dropping unsynced writes), 200 rounds | Every message after its `250` is there and readable. The same run must **fail** with one sync removed, or it proves nothing |
| Upgrade killed at every step | Old or new, never neither, nothing lost |
| Disk full, then grown | Refuses, recovers, loses nothing |
| Restore from the off-site copy | §7's rehearsal, numbers changed, client reads the right mail. DAV tokens from before and after the copy, and from mid-paging, each lead to a full sync, with and without a write after the restore; the same copy restored twice |
| One mailbox refused, one full, an alias and a mailbox removed with mail spooled | Colleagues' mail arrives throughout; the held mail arrives once the cause is gone. With the VM dead instead: `451` after an hour, open again after |

**RocksDB comparison:** the same recorded operations on both backends, results compared key by key. For speed, a test-only build
that syncs RocksDB's commits, on production-like disks, runs alternating. Acceptable: 5 deliveries a second on one connection.
RocksDB is never shipped.

**Clients, by hand, before customers:** Thunderbird (mail, calendar, contacts, automatic setup), Apple Mail on a Mac and an
iPhone with the profile, one Android client with DAVx⁵, Outlook. For each: set up, send, receive, reply and thread
both ways, move to Junk, search, a 20 MB attachment, a revoked password, a server restart.

## 13. Order of work

Each gets the adversarial review that isolation changes get. "Test" is needed for Joe's mailbox, "customers" before anyone
else's.

| PR | What | Needs | For |
|---|---|---|---|
| 1 | **Exhaustive VM roles**, then keep-warm keyed by VM id. No behaviour change | – | test |
| 2 | **The host's tables**, mailbox and alias rules, `RCPT` decision, API and CLI for them. Nothing delivers yet. The list of needs and the check before each start (§3.1), with no name in it yet | – | test |
| 3 | **The layer**: bake, settings file, first boot in the agent, process test of §12. Fork: source offer in IMAP, after-restore command (§7) | – | test |
| 4 | **The `.mail` VM**: role, disk, jail and caps, fence, memory budget, wake and sleep, teardown, re-adoption | 1, 3 | test. Built, off; passed on a real VM |
| 5a | **The VM follows the table**: management client, reconciler, header `From` script | 2, 4 | test. Built, off |
| 5b | **People get in**: app passwords, setup link and its page, cutting sessions | 5a | test. Built, off |
| 6 | **Inbound**: server's LMTP relay, header removal, room, probe, held and set-aside mail (§5.4). Switches PR 2's table on; server and edge can now do `mailboxes`. Built; off until the operator gives mail VMs memory ([mail-vm.md](mail-vm.md)) | 5 | test |
| 7 | **Client ports**: sockets, TLS names and wildcard certificate, 587 prologue, PROXY, limits | 1; whole path with 4 | test. Built, off |
| 8 | **`personal`**, in two PRs. 8a: the stream's reader, records and rules. 8b: admission by VM role, one submission, failure notices, ids both ways | 8a: 2. 8b: 4, 6, 8a | test |
| 9 | **Platform-domain grant** and reserved labels. The server can now do `platform-mail-domain` | 2, 8a | test |
| 10 | 10a: **DAV through the proxy**. Built, off. 10b: SRV checks, autoconfig, autodiscover, Apple profile. Built, off; not tried with real programs | 4, 7 | 10a: test. 10b: customers |
| 11 | **Console** Mail section (§8.3). Built. Not yet: last good backup, blocked sign-ins (no API), operator actions (CLI only; §8.3) | 2, 5 | customers |
| 12 | **Upgrade** with copy and way back | 4 | customers |
| 13 | **Backups for `.mail`**: copy job and its status, keeper's check, restore. Built; rehearsed from end to end on a test machine, `--replace` under a running VM too (§7 has what that leaves open: a real restart of the machine, a provider's bucket, a mailbox of real size, mail programs with old state) | 4; disk-backups PRs 1, 2, 4, 5, 7 | customers |
| 14 | **Export**, in three PRs. 14a: one mailbox read into a tar archive (`jkbase-mail-admin/src/export/`). Built. 14b: the job, its API and command. Built, off. 14c: calendars and contacts in it. Built, off | 5 | customers |
| 15 | **Source archive** and its URL | 3 | customers |
| 16 | Holiday replies | 8b | later |
| 17 | **Fork: deleted mail that isn't cleaned up yet counts** against its mailbox (§3.4) | 3 | customers |
| 18 | **Wrong passwords per IP and project** (§4.3), counted from the VM's sign-in events | 5b, 7 | customers. Built, off; showing and clearing them needs an API first |
| 19 | **Fork: a message with a bare CR or LF is refused** on every listener others reach. Some mail programs end a line there, and would see a second `From` that the script of 5a can't | 3 | customers |

**4 comes in parts:** first the jail for a runtime VM (`crates/jkbase-orch/src/vm/jailed.rs`; which nothing uses yet), then the role
with its fence, disk and lifecycle. The jail passed on a real VM on 2026-12-24 (`examples/jailed_vm_smoke.rs`, kernel 7.0): the
limits on CPU, processes and memory held when run into, and the VM was adopted, slept, and woke as another uid on another loop
device. The file-size limit was only read back, and what the guest does with its disk and network wasn't looked at.

The role passed on a real VM the same day (`mail_vm/onbox.rs` and `tap/mail_fence_onbox.rs`, kernel and network of a test
machine, in a namespace of their own). From inside, a mail VM reached the host's submission port and nothing else, and forged frames
didn't get out. It slept, woke, was adopted by the next server, and was replaced when it died or hung. Its mail outlived that, a
server killed during launches and hibernates, and a full disk that then grew. A client at PR 7's ports woke it, signed in by IMAP and
on both submission ports, and stored a message. Not looked at: submitting a message, timed jobs, many mail VMs side by side.

A jailed VM isn't snapshotted into the host's RAM as other VMs are: Firecracker can't open our file from inside the jail. It
writes to the disk itself (`snapshot_into_dir`), and until that is done the sleep can't be called off.

**1, 2 and 3 can start now**, side by side. After 2: 8a, then 9. After 1: 7, against a scripted backend. After 4: 5, 10 and 12.
Then 6, then 8b. The check of §3.1 must be installed on
the server before 6 or 9 is used.

In rhypedb and the fork:

| Item | When |
|---|---|
| Block checksums (rhypedb #135) | Before customers. A format change is far cheaper before there is mail to convert |
| Power-loss test (§12) | Before customers; the harness can be written now |
| Body cleanup against re-use of the same body: Stalwart may delete one that was just referenced again [R, not tested] | Test with PR 3. If real, fix in the fork before customers |
| 4 syncs per body (one file, three directories) | After launch. Syncing a directory only when newly made leaves about 2. Needs the power-loss test first |
| Speed against RocksDB | Not a blocker: far above what one project's mail needs. Compare fairly (§12), then decide |

**What the test mailbox may do without:** backups, checksums, upgrade path, console. It is told so: its mail can be lost.

## 14. Decisions (Joe, 2026-12-24)

All as recommended.

1. **Price by project, not by mailbox.** A mail server takes the same memory for one mailbox as for ten. A fixed monthly
   price per project with some mailboxes included, plus storage. The sum waits for PR 4's memory figure.
2. **Up to a day of mail can be lost if the server's disk dies**, since copies are nightly. Accepted for the start; customers
   are told up front.
3. **Publishing our Stalwart changes.** The licence requires offering them to every user, Joe aside. A downloadable archive per
   version, ready before the first customer. Since 2026-12-29 in a public repository of its own (§8.4).
4. **No forwarding to outside addresses, and holiday replies only after the first release.** Forwarding would send other people's
   spam under our name.
5. **Passwords are generated, one per device; nobody picks their own.** Safer, and slightly less familiar.
6. **The DNS records for `jkbase.app` in [§9](#9-the-first-mailbox-joeleaverjkbaseapp), one by one.** `mail.jkbase.app` is approved
   and created. The rest come back for approval with exact values when the test mailbox is ready.
