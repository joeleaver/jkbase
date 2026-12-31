# Mailbox client ports: switching them on and off

jkbase-server serves mail programs on 993 (IMAP), 465 and 587 (submission) for the
[managed mailboxes](managed-mailboxes-design.md) (§4). **Off by default:** without `--mailbox-ports`
(`JKBASE_MAILBOX_PORTS=true`) it opens none of them and orders no certificate, and neither
`provision.sh` nor `deploy-server.sh` installs their sockets. The hosted platform has them on since 2026-12-29/30.

A session leads to the project's mail VM ([mail-vm.md](mail-vm.md)) once its mailboxes are `on`. While no
project has a mailbox, a server with the ports on does the TLS handshake and then turns every client away.

While a project's VM hasn't yet been told of a revoked password or a suspended or deleted mailbox, all of that project's clients
get "try again later" ([mail-vm.md](mail-vm.md), "Its accounts"). Its open sessions are cut then too, and mail programs connect
again by themselves.

A VM's private address can go to another project's VM once it is gone. So after connecting, and before the first byte (which says
who the client is), the host asks whether the same start of the same VM still runs there. If another start does, it closes and
connects anew within the same 10 s; if none does, the client is told "try again later". This holds for calendars and contacts too.

With the ports come **calendars and contacts** (CalDAV, CardDAV; design §4.5) at `https://<mbx_id>.mail.<domain>`, on the public 443
that is there already: no socket of their own, but TLS and the same `*.mail` certificate. Without `--mailbox-ports` these names
are like any that nobody has: "project not found".

With the ports, TLS and mailboxes all on, `autoconfig.<domain>` and `autodiscover.<domain>` tell Thunderbird and Outlook the servers
of a customer's domain (design §8.6). **They then belong to the platform, whoever had a project or site of that name before:** look
for one first. They need no certificate of their own (`*.<platform>` covers them), but must resolve to the server.

A project can also have a **readable name** such as `mail.example.com`, and the one with the platform's mail domain `imap.<domain>` and
`smtp.<domain>` (design §4.1): `jkbase mail mailboxes server-name`. These work on the same ports, each customer's name with a certificate of its own,
ordered only once its DNS leads here. When `imap.` and `smtp.` are set, **they belong to the platform on 443 too**, whoever had a project of that name before.

## Before

| What | Why |
|---|---|
| `mail.<platform>` has an `A` record of its own | Without one no certificate is ordered: the challenge record `_acme-challenge.mail.<platform>` can stop `*.<platform>` from answering for the page there |
| `*.mail.<platform>` `A` → the server's public IPv4, unproxied, no `AAAA` | The names mail programs connect to. The sockets are IPv4 |
| The DNS backend can list records | Cloudflare's can. The RFC 2136 one can't, so there the certificate is never ordered |
| TCP 993, 465 and 587 open to the public address, in the host's firewall and the provider's | |

## On

The sockets belong to systemd, like the proxy's, so an upgrade refuses no connection. `ADDR` is the
server's public IPv4.

```bash
ADDR=203.0.113.1
sudo install -m 0644 tools/units/jkbase-mailbox-*@.socket /etc/systemd/system/
sudo tee /etc/systemd/system/jkbase.service.d/40-mailbox-ports.conf > /dev/null << DROPIN
[Unit]
# Wants=, not Requires=: the platform starts without its mail ports.
Wants=jkbase-mailbox-imaps@$ADDR.socket jkbase-mailbox-submissions@$ADDR.socket jkbase-mailbox-submission@$ADDR.socket
After=jkbase-mailbox-imaps@$ADDR.socket jkbase-mailbox-submissions@$ADDR.socket jkbase-mailbox-submission@$ADDR.socket
[Service]
Sockets=jkbase-mailbox-imaps@$ADDR.socket
Sockets=jkbase-mailbox-submissions@$ADDR.socket
Sockets=jkbase-mailbox-submission@$ADDR.socket
Environment=JKBASE_MAILBOX_PORTS=true
DROPIN
sudo systemctl daemon-reload
sudo systemctl enable jkbase-mailbox-{imaps,submissions,submission}@$ADDR.socket
```

Then restart the server the way a deploy does. It starts the sockets, takes them over and orders
`*.mail.<platform>` in the background; until that is issued every handshake fails. The log says `mail client port
listening` for each, or why one stays closed. A closed mail port never keeps the server from
starting.

Check from outside:

```bash
openssl s_client -connect $ADDR:993 -servername mbx-test.mail.<platform> </dev/null | openssl x509 -noout -ext subjectAltName
openssl s_client -connect $ADDR:587 -starttls smtp -servername mbx-test.mail.<platform> </dev/null | openssl x509 -noout -ext subjectAltName
```

## Off

Sockets first: one that systemd holds and nobody accepts from leaves its clients hanging. The same before going
back to a version without these ports.

```bash
sudo systemctl disable --now jkbase-mailbox-{imaps,submissions,submission}@$ADDR.socket
sudo rm /etc/systemd/system/jkbase.service.d/40-mailbox-ports.conf
sudo systemctl daemon-reload
```

Then restart the server. The certificate stays on disk and is no longer renewed.

## Limits

First values, in `MailLimits` (`jkbase-proxy/src/mail_ports/mod.rs`). An IPv6 address counts as its /64.

| Limit | Value | Beyond it |
|---|---|---|
| New connections per address, all three ports together | 60 a minute | closed |
| Open connections in all | 8,192 | closed |
| From accept to finished TLS, the lines before `STARTTLS` included | 10 s | closed |
| Commands before `STARTTLS`; bytes in a line | 20; 512 | `421`; `500`, then closed |
| Open connections per address and project | 100 | "try again later" |
| Open connections per project | 500 | "try again later" |
| Wrong passwords per address and project, those for calendars and contacts included | 20 in 10 minutes | "try again later" for 15 minutes |
| Waking the VM; connecting to it | 60 s; 10 s | "try again later" |
| Silence, both ways | 35 minutes | closed |
| One side doesn't take the next bytes | 60 s | closed |
| Silence once one side has closed | 5 s | closed |
| At an upgrade: no byte either way, if at its start the client was owed no answer and had last spoken over 3 s before | 0.5 s | closed |
| At an upgrade: any other session | 3 s from the start of the upgrade | closed |

Calendars and contacts, in `DavLimits` (`jkbase-proxy/src/mail_dav/mod.rs`), per request:

| Limit | Value | Beyond it |
|---|---|---|
| Requests per address | 1,200 a minute | `429` |
| At once per address, all projects together | 256 | `429` |
| At once in all | 4,096 | `429` |
| At once per address and project; per project | 32; 128 | `503` |
| Body | 25 MiB | `413` |
| Waking the VM; connecting to it | 60 s; 10 s | `503` |
| Silence of whoever's turn it is | 60 s | `504`, or cut short |
| Request and answer in all | 10 minutes | `504`, or cut short |
| Wrong passwords per address and project, those at the mail ports included | 20 in 10 minutes | `429` for 15 minutes |
| Wakes by addresses not let in within 7 days, per project | 4 an hour | `503` until it is awake |

256 is eight projects at their limit of 32: an office behind one address meets that limit first, unless it keeps more than eight
projects busy at once. And it is a sixteenth of the total, so one address can't fill that.

The last two are kept in memory: a restart of the server forgets them, and who was let in.

Wrong passwords at the mail ports are heard from the VMs: every 2 s the server asks each running one
for the addresses (`jkbase-server/src/mail_vm/wrong_passwords.rs`). So an address gets the tries of up to 2 s
more, on the connections it has and those it makes. A session that gives a wrong
password while its address is refused is ended the same way. What isn't counted:

- what a VM noted before the first time it is asked, after the server's start or its own cold start;
- when a VM stops, what it hadn't been asked for yet. One that only sleeps keeps it;
- beyond 512 between two questions, the oldest.

Each connection is up to two file descriptors: 8,192 take 16,384 of the unit's 65,536.
