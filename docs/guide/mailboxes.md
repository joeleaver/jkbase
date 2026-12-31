# Mailboxes

Give the people at your domain real mailboxes (mail, calendars and contacts) that they read in their own
mail programs, hosted with your project.

## Quick start

You need three things first:

1. A project that a platform operator has **approved for mail**.
2. A **verified mail domain** on it: a verified custom domain ([domains](domains.md)) that you then add for
   mail ([sending mail](sending-mail.md)).
3. For your people to **send** mail: the project's sending approval.

```bash
jkbase mail approval request --note "mailboxes for our staff"   # wait for the operator
jkbase mail domain add example.com                              # prints the DNS records; publish all but the MX
jkbase mail domain verify example.com
jkbase mail outbound request --note "staff write to customers"  # so mailboxes can send

jkbase mail mailboxes enable
jkbase mail mailboxes status                                    # until the mail server is on
jkbase mail mailbox add jo@example.com
jkbase mail mailbox invite jo@example.com                       # a link for Jo, which shows a password once
```

Then point the domain's **MX** record at the platform, last (see [Moving your mail here](#moving-your-mail-here)).
Commands take the project from `jkbase.toml`, or from `--project my-app`.

## In the console

Everything on the **Mail** tab of the console works the same way:

| Card | What you do there |
|---|---|
| Approval | **Ask for approval** (later **Change the note**) |
| Domains | **Add for mail**, **Show DNS records**, **Check records** |
| Mailboxes | **Turn on mailboxes**, **Add mailbox** (size in GiB), then **Manage** on a mailbox |
| Sending | **Ask to send**; today's use of the sending ceiling, and recent failures |
| Mail program settings | Server names and ports |
| Mail that is waiting | Letters not delivered yet: **Deliver again**, **Delete** |

**Manage** has **Save size**, **Add alias**, **Make app password**, **Make a setup link**, **Export**,
**Suspend** / **Resume** and **Delete mailbox**. Server names of your own and the change log are only in the CLI.

## Switching mailboxes on

`jkbase mail mailboxes enable` gives the project its own mail server. `status` shows whether it is on and how
many mailboxes the project may have. If the platform can't take another mail server just now, it says so;
try again later, or ask the operator.

## Mailboxes and aliases

```bash
jkbase mail mailbox add jo@example.com --quota 5G
jkbase mail mailbox list
jkbase mail mailbox set jo@example.com --add-alias sales@example.com
jkbase mail mailbox set jo@example.com --remove-alias sales@example.com
jkbase mail mailbox set jo@example.com --quota 10G
```

- Before the `@`, use lowercase letters, digits, `.`, `_` and `-`. The domain must be a verified mail domain
  of the project.
- An **alias** is another address that delivers to the mailbox, on any mail domain of the project. A mailbox
  can send as its own address or one of its aliases. An address belongs to one mailbox. Mail to
  `jo+anything@example.com` arrives at `jo@example.com`.
- `postmaster@` and `abuse@` always reach somebody. The first mailbox on a domain gets both as aliases.
  Move them by adding them to another mailbox; you can't drop them while the domain has mailboxes.
- An address that is a mailbox goes to the mailbox. Other addresses at the domain go to your app, if it
  [receives mail](receiving-mail.md).

## Size and storage

A mailbox holds 2 GiB unless you say otherwise (`--quota 512M` to `50G`). A full mailbox puts new mail off:
the sender's server tries again.

The project's mail disk counts against its [storage quota](quotas.md), by what you **promise**, not what is
used: 1.25 times the sum of the mailbox sizes, plus 512 MiB. One 2 GiB mailbox takes 3 GiB; five take 13 GiB.
The disk never shrinks, and a deleted mailbox counts until it is gone for good. Mail also counts toward the
project's monthly bandwidth; over that quota the project sleeps and sends nothing.

## Passwords and setup links

Each mail program or device signs in with its own **app password**. Only the project's owner can make one.

```bash
jkbase mail mailbox password add jo@example.com --name "Jo's phone"   # prints the password once
jkbase mail mailbox password list jo@example.com                      # names and tags, never passwords
jkbase mail mailbox password rm jo@example.com <tag>
```

To hand a mailbox to somebody without seeing their password, make a **setup link**:

```bash
jkbase mail mailbox invite jo@example.com            # prints the link
jkbase mail mailbox invite jo@example.com --cancel   # withdraws it
```

Whoever opens it first and presses **Show my password** gets one app password, the server settings, and, for
iPhone, iPad and Mac, a profile that enters everything but the password. The link works once and for 7 days.
A new link ends the old one. Send it only to the person it is for.

A password is shown once, and the mailbox gets a letter whenever one is made. Revoking one can't be undone,
and every mail program of the project is cut off and connects again by itself.

## Setting up mail programs

### Automatically

Publish these records and many mail programs find the servers from the address alone. `jkbase mail domain
list` shows them with your values, and `jkbase mail domain verify` checks them. They are optional.

| Name | Type | Value |
|---|---|---|
| `_imaps._tcp.example.com` | SRV | `0 1 993 <server>` |
| `_submissions._tcp.example.com` | SRV | `0 1 465 <server>` |
| `_caldavs._tcp.example.com` | SRV | `0 1 443 <server>` |
| `_carddavs._tcp.example.com` | SRV | `0 1 443 <server>` |
| `_autodiscover._tcp.example.com` (Outlook) | SRV | `0 1 443 autodiscover.jkbase.app` |

`<server>` is your mail server's name, such as `mbx-….mail.jkbase.app`; copy it from the printed records.

### By hand

`jkbase mail mailbox settings` (or the console's **Mail program settings**) prints the server name.

| What | Value |
|---|---|
| Incoming (IMAP) | `<server>`, port 993, SSL/TLS |
| Outgoing (SMTP) | `<server>`, port 465, SSL/TLS; or port 587, STARTTLS |
| Calendars (CalDAV) | `https://<server>/.well-known/caldav` (many programs need only `<server>`) |
| Contacts (CardDAV) | `https://<server>/.well-known/carddav` |
| User name | the mailbox's full address |
| Password | one of its app passwords |

### A server name of your own

If you'd rather people see `mail.example.com` (needs a CLI newer than 0.3.0):

```bash
jkbase mail mailboxes server-name set mail.example.com    # prints a CNAME record to publish
jkbase mail mailboxes server-name check mail.example.com  # looks it up and gets its certificate
jkbase mail mailboxes server-name list
jkbase mail mailboxes server-name rm mail.example.com
```

The name is one word in front of a verified mail domain, not one a website uses, and you can have up to 5 per
domain. The original name always works too. Removing a name breaks programs that use it, and it stays reserved
for your project; `--release` gives it up, and whoever then has the domain receives the passwords old programs
still send there.

## Sending and receiving

**Sending** needs the project's sending approval. Letters leave from the mailbox's own address or an alias.
All mailboxes of a project share a daily ceiling, apart from your app's. If an address bounces 3 times in
7 days, mail to it is refused for 7 days. Too many bounces or spam reports pause mailbox sending. See
[sending mail](sending-mail.md).

**Receiving** needs the MX record: `example.com MX 10 mx.jkbase.app`.

**Spam** goes to the **Junk** folder: mail that fails the sender checks, or that the filter scores as spam.
Nothing is thrown away or rejected on its score. There is nothing to configure.

**Waiting mail** is mail we accepted and couldn't deliver yet (the mailbox is full, or the mail server didn't
take it). Only the owner can see it:

```bash
jkbase mail mailbox held list                 # or: held list jo@example.com
jkbase mail mailbox held deliver <id>         # or: held deliver --all jo@example.com (up to 4 hours)
jkbase mail mailbox held rm <id>              # gone for good
```

After 14 days a letter is set aside; at least 30 days after you were told of that, it is deleted.

## Moving your mail here

There is no import tool. Move in this order, and nothing bounces:

1. Add and verify the mail domain, publishing every record **except the MX**. Your mail keeps arriving at the
   old provider.
2. Get sending approved, switch mailboxes on, and make every mailbox and alias. **Any address you forget
   bounces after the move.**
3. Give each person their password, and copy their old mail with their mail program: add both accounts and
   copy the folders across. Import calendars and contacts the same way.
4. Change the **MX** record.
5. Copy whatever arrived at the old provider meanwhile. Then add the SRV records.

## Export

```bash
jkbase mail mailbox export jo@example.com --bucket my-bucket   # start
jkbase mail mailbox export jo@example.com                      # how it goes
```

The result is one tar archive in [your bucket](object-storage.md), at
`mailbox-exports/<address>/<time>-<id>.tar`: letters as `.eml`, events as `.ics`, contacts as `.vcf`, and
JSON files with folder names and flags. An archive without `complete.json` is incomplete. It counts against
your storage quota. Only the owner can export, the mailbox gets a letter saying so, and one export per project
can wait at a time.

## Suspending, switching off, deleting

```bash
jkbase mail mailbox suspend jo@example.com     # nobody signs in; mail still arrives
jkbase mail mailbox resume jo@example.com
jkbase mail mailbox rm jo@example.com          # mail to it is refused at once
jkbase mail mailbox undelete jo@example.com    # within 30 days
jkbase mail mailbox log                        # who changed what
```

- After `rm` the mail is destroyed after 30 days. Until then the address stays taken.
- `jkbase mail mailboxes disable` switches all mailboxes off and **deletes nothing**: nobody can read or send,
  and arriving mail is put off (the sender's server retries, usually for some days). `enable` brings it back.
- `jkbase mail mailboxes delete` (console: **Delete all mail**) destroys every mailbox, letter, calendar,
  contact and password for good. Only when switched off, and it asks for the project's name.
- `jkbase project delete my-app` asks before it takes mailboxes with it; `--delete-mailboxes` doesn't ask.
- Removing a mail domain stops mail there.

## Backups

Where the operator runs [off-server backups](backups.md), mailboxes are copied once a day, so losing the
server's disk can lose up to a day of mail (more if copies are late). Restoring is the operator's job.
Afterwards `jkbase mail mailboxes restored` shows what changed; an app password the mail server no longer
knows shows as `lost`, so make a new one. `jkbase backup` shows the state of your copies; very large mail
disks aren't copied (see [backups](backups.md)).

## Limits

| What | Limit |
|---|---|
| Mailboxes per project | 10 (an operator can raise it, to at most 200) |
| Mailbox size | 2 GiB by default, 512 MiB to 50 GiB |
| Aliases per mailbox | 20, plus `postmaster@` and `abuse@` |
| App passwords per mailbox | 20 |
| Setup link | works once, 7 days |
| Sending, all mailboxes together | 200 recipients a day (UTC) unless an operator raises it; 20 letters a minute |
| Recipients per letter | 50 |
| Letter size, in or out | 25 MiB |
| Received per mailbox | 5,000 letters a day |
| Deleted mailbox kept | 30 days |

There is no separate price for mailboxes: they use your project's [quotas](quotas.md).

## What isn't there

- **No webmail.** People use their own mail programs.
- **No forwarding** to outside addresses, **no holiday replies** and no server-side filter rules.
- No shared mailboxes or folders.
- No import tool (see [Moving your mail here](#moving-your-mail-here)).

The mail server is a modified version of Stalwart; [how to get its source](../mail-source.md). Operators:
[running mail](../operating-mail.md).
