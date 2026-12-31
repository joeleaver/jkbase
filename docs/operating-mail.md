# Operating mail

For the platform operator: setting up a customer's mail, and running it day to day. What the customer can do
is in [mailboxes](guide/mailboxes.md), [sending mail](guide/sending-mail.md) and
[receiving mail](guide/receiving-mail.md).

Operator commands read the admin token from `JKBASE_ADMIN_TOKEN` (or `--admin-token`). Keep it in the
environment, never in a file in a repository.

## Switching mail on for a platform

A self-hosted platform has mail off until you set it up:

- [Mail activation runbook](mail-activation-runbook.md): the mail edge, DNS, the sending provider, port 25.
- [Mail VMs](mail-vm.md): memory, the mail layer and its source offer, **the first mailbox** (which can't be
  undone).
- [Mailbox client ports](mailbox-client-ports.md): 993, 465, 587, calendars and contacts.
- [Mail layer](mail-layer.md): building the mail server.

## Setting up a customer's mail

With the token, signed in as anybody, the steps marked `--as-operator` work on a project of another owner. What
they make is the owner's and counts against the owner's limits. Except on
`mail mailboxes enable`, `--as-operator` needs a CLI newer than 0.3.0.

**First, the owner adds and verifies the custom domain** (`jkbase domain add example.com`, then
`jkbase domain verify example.com`; see [domains](guide/domains.md)). You can't do that for them. Then, in this
order:

```bash
# 1. Approve the project for mail (needed before a mail domain can be added).
jkbase mail approval approve <project>

# 2. Add the mail domain. It prints the DNS records.
jkbase mail domain add example.com --project <project> --as-operator

# 3. Have the DNS records published, all EXCEPT the MX (the domain's mail keeps going where it goes now).

# 4. Verify.
jkbase mail domain verify example.com --project <project> --as-operator
jkbase mail domain list --project <project> --as-operator          # status and records

# 5. Ask for and approve sending.
jkbase mail outbound request --project <project> --as-operator --note "what they send, to whom"
jkbase mail outbound approve <project>
jkbase mail outbound status --project <project> --as-operator

# 6. Switch mailboxes on.
jkbase mail mailboxes enable --project <project> --as-operator
jkbase mail mailboxes status --project <project> --as-operator     # until it is on

# 7. Add each mailbox.
jkbase mail mailbox add jo@example.com --quota 5G --project <project> --as-operator

# 8. Aliases: every address the domain receives now needs a mailbox or an alias.
jkbase mail mailbox set jo@example.com --add-alias sales@example.com --project <project> --as-operator
jkbase mail mailbox list --project <project> --as-operator
```

9. **Change the MX** to `10 mx.<platform domain>`, last. Moving it earlier bounces mail.
10. **Add the SRV records** ([the list](guide/mailboxes.md#automatically)). `domain list` shows them once
    mailboxes are on.

Old mail is copied by the users with their mail programs
([moving your mail here](guide/mailboxes.md#moving-your-mail-here)).

The server logs each such call as `operator, for the owner: …`, with the project, its owner and who was signed
in. In the owner's `jkbase mail mailbox log`, switching on and each mailbox change are by `operator`; mail
domains and the sending request aren't in it.

### What stays the owner's

The token means nothing for these (the project answers as if it weren't there; suspending answers `403`):

- App passwords and setup links, so the customer makes their own password. Ask them to run
  `jkbase mail mailbox invite jo@example.com` or use **Manage** on the console's Mail tab.
- Export, waiting mail, client settings, the change log and server names (`mail mailboxes server-name`).
- Mail keys and the send log.
- Suspending, deleting and undeleting a mailbox; switching mailboxes off or deleting their mail.
- Rotating or removing a mail domain, and the suppression list (`suppression list`, `remove`).

## Running it

### Approvals

```bash
jkbase mail approval queue                       # requests, approvals, revocations
jkbase mail approval approve <project> --note "…"
jkbase mail approval revoke <project> --note "…" # stops ALL the project's mail; deletes nothing

jkbase mail outbound queue
jkbase mail outbound approve <project>           # the project must have asked, and be approved for mail
```

Approving again restores mail after a revoke, but not mailboxes by themselves: the owner runs
`jkbase mail mailboxes enable` again.

### Pausing sending, suppressions, limits

```bash
jkbase mail outbound pause <project> --note "…"                  # all its sending
jkbase mail outbound pause <project> --stream personal --note "…" # one stream
jkbase mail outbound unpause <project> [--stream …]
jkbase mail outbound global-pause on|off --note "…"              # all outbound mail on the platform
jkbase mail suppression lift <project> someone@example.com       # also lifts a complaint
```

Streams are `transactional`, `marketing` and `personal` (mailboxes). Lifting a pause that the reputation gate
set restarts warm-up. Raise a project's daily sending or receiving ceilings with
`jkbase quota --project <project> --set-mail-per-day N` (and `--set-mail-received-per-day`,
`--set-mail-spool-mib`) with the token set.

### Mail servers

```bash
jkbase mail admin planes                                  # every project with mailboxes, and memory reserved
jkbase mail admin limits <project> --mailboxes 25         # default 10, at most 200
jkbase mail admin upgrade <project>                       # or --all
jkbase mail admin give-up-disk <project> <disk>           # disk name from `planes`; gone for good
jkbase mail admin restored <project>                      # how the last restore of its mail stands
jkbase mail admin drop-restored-queue <project>           # only after the restore's steps failed
```

- Each project with mailboxes reserves 640 MiB of `JKBASE_MAIL_VM_BUDGET_MIB`. When it is used up, switching
  mailboxes on is refused.
- **Upgrade** goes one server after the other, the project with mail on the platform's domain first, and stops
  at the first that fails; run it again to carry on. Each is unreachable while its mail disk is copied. The
  copy from before is kept for 7 days; `--give-up-copy` (only with named projects) deletes it to upgrade again
  sooner.
- A replaced or kept disk holds the only copy of mail that arrived between the restored copy and the restore.
  Give it up only once nobody needs it.
- Restoring mail disks from backup: [restoring the control store and disks](restore-control.md).

### Mail on the platform's own domain

One project can have mail on the platform domain itself, and can then write as the platform. Install the start
check first ([start-check.md](start-check.md)).

```bash
jkbase mail admin platform-domain                          # who has it, and its DNS records
jkbase mail admin grant-platform-domain <project>
jkbase mail admin withdraw-platform-domain <project>       # destroys its signing keys
```
