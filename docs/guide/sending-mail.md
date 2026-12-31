# Sending mail

Send mail from your app, signed as your own domain, over an HTTPS call or plain SMTP.

Mail is switched on per project by an operator: first for mail at all, then again for sending. On a
self-hosted platform nothing here works until the operator has set mail up
([operating mail](../operating-mail.md)).

This guide is about mail your **app** sends. For receiving it, see [receiving mail](receiving-mail.md); for
addresses that people read, see [mailboxes](mailboxes.md).

## A working example

Once the project is [set up](#setting-it-up) and you hold a sending key:

```bash
curl https://mail.jkbase.app/v1/send \
  -H "Authorization: Bearer $MAIL_KEY" \
  -H "Content-Type: application/json" \
  -d '{"from":"My App <hello@example.com>","to":["ada@example.org"],
       "subject":"Welcome","text":"You are in."}'
```

```
202 {"id":"…","message_id":"…"}
```

The same from a [server](servers.md) in Node, with the key held as a [secret](secrets.md)
(`jkbase secret set MAIL_KEY=jkmk_…`, then deploy):

```js
export async function sendMail(to, subject, text) {
  const res = await fetch("https://mail.jkbase.app/v1/send", {
    method: "POST",
    headers: { authorization: `Bearer ${process.env.MAIL_KEY}`, "content-type": "application/json" },
    body: JSON.stringify({ from: "My App <hello@example.com>", to: [to], subject, text }),
  });
  const body = await res.json();
  if (!res.ok) throw new Error(`mail refused: ${body.code}: ${body.error}`);
  return body.id;
}
```

On a self-hosted platform the host is `mail.<your platform domain>`.

## Setting it up

Everything below is also on the project's **Mail** tab in the [console](console.md). In the CLI, run
`jkbase mail …` inside the project folder, or add `--project my-app`.

### 1. Ask for mail

```bash
jkbase mail approval request --note "receipts and password resets for our shop"
jkbase mail approval status
```

An operator approves it. The note is at most 500 bytes. Console: **Ask for approval**. If an operator later
revokes the approval, sending stops and nothing is deleted.

### 2. Add your domain

The domain must first be a verified custom domain of the project ([domains](domains.md)):
`jkbase domain add example.com`, then `jkbase domain verify example.com`. Then:

```bash
jkbase mail domain add example.com
```

Console: **Add for mail**. A project can have 5 mail domains. One you never verify is dropped after 7 days.

### 3. Create the DNS records

The command prints them; `jkbase mail domain list` (console: **Show DNS records**) shows them again. Create
them exactly as printed, at your DNS provider. Their shape, for `example.com` on jkbase.app:

| Name | Type | Value | Needed |
|---|---|---|---|
| `jk1._domainkey.example.com` | CNAME | `jk1.dom-<id>.dkim.m.jkhost.app` | yes |
| `jk2._domainkey.example.com` | CNAME | `jk2.dom-<id>.dkim.m.jkhost.app` | yes |
| `bounce.example.com` | CNAME | `dom-<id>.bounce.m.jkhost.app` | yes |
| `_dmarc.example.com` | TXT | `v=DMARC1; p=none;` | recommended |
| `example.com` | MX | `10 mx.jkbase.app` | only to [receive mail](receiving-mail.md) |

You don't need an SPF record on the domain itself: `bounce.example.com` points at one that covers the
sending service. If you already have a DMARC record, keep it. Change the MX record only when you want
jkbase to receive the domain's mail, because it moves all of it. With [mailboxes](mailboxes.md) there are
also optional SRV records for mail programs.

### 4. Verify

```bash
jkbase mail domain verify example.com
```

Each record reads `ok`, `missing` or `lookup_failed`. The domain stays `pending` until the required ones are
`ok`, then reads `verified`. Console: **Check records**. This needs the mail approval from step 1.

You can then send from any address at `example.com` or a subdomain of it.

`jkbase mail domain rotate example.com` makes a new signing key with no DNS change: the new key takes over
once its record has been visible for an hour. `jkbase mail domain remove example.com` deletes the keys;
adding the domain again gives new record values.

### 5. Ask to send

```bash
jkbase mail outbound request --note "order receipts to our customers, who sign up at checkout"
jkbase mail outbound status
```

Say what you send, to whom, and how they signed up. An operator approves it; this is separate from step 1.
The status also shows each stream's cap, today's count, the last 7 days of sends, bounces and complaints,
and any pause. Just after approval a send may answer "approved but not ready yet": try again shortly.
Console: **Ask to send**.

### 6. Make a sending key

```bash
jkbase mail key create --label production   # the secret is shown once
jkbase mail key list
jkbase mail key revoke <KEY_ID>
```

A key starts with `jkmk_`, belongs to one project, and only sends. A project can have 25.
Console: **Make a key** and **Revoke**.

## The HTTP API

`POST https://mail.jkbase.app/v1/send` with `Authorization: Bearer jkmk_…` and a JSON body. Unknown fields
are refused.

| Field | Meaning |
|---|---|
| `from` | Required. `a@example.com` or `Name <a@example.com>`, on a verified mail domain. |
| `to`, `cc`, `bcc` | Lists of addresses. `bcc` is not written into the message. |
| `reply_to` | Where replies go. |
| `subject` | Required. |
| `text`, `html` | At least one. |
| `headers` | Extra headers, as an object. |
| `stream` | `"transactional"` (default) or `"marketing"`. |
| `list` | Required for marketing: the list this mail belongs to. |
| `raw` | A complete message, base64. Then give only `to`, `stream` and `list` besides. |

- Recipient addresses must be ASCII.
- **Attachments** go in `raw`: build the whole message (RFC 5322, CRLF line ends) with any mail library.
  `from` is read from the message and must be on your domain; `to` lists who actually receives it.
- You can't set the headers the platform or the message format own: `From`, `To`, `Cc`, `Bcc`, `Subject`,
  `Date`, `Message-ID`, `Reply-To`, `Sender`, `Return-Path`, `Received`, `DKIM-Signature`,
  `Authentication-Results`, `MIME-Version`, `List-Unsubscribe(-Post)`, or anything starting `Content-`,
  `ARC-`, `X-SES-` or `Jkbase-`.

### Answers

`202` means the message is stored and will be delivered; `id` is what the send log shows. Errors are
`{"error": "…", "code": "…"}`:

| Status | `code` | Meaning |
|---|---|---|
| 401 | `unauthorized` | Unknown or revoked key, or the project can't send now (not approved, paused, over bandwidth). |
| 403 | `not_approved`, `paused`, `from_not_allowed` | Sending is not approved, is paused, or `from` isn't on your domain. |
| 422 | `suppressed`, `unsubscribed`, `bad_recipients`, `bad_stream`, `bad_list`, `stream_unavailable` | Fix the request or the recipients. One bad recipient refuses the whole send. |
| 400 | `bad_request`, `invalid_message`, `bad_body` | The body or message is malformed. |
| 408 | `timeout` | The body arrived too slowly. |
| 413 | `too_large` | Over the size limit. |
| 429 | `rate_limited`, `too_many_requests`, `queue_full` | Daily cap, per-minute rate, too many requests at once, or too much mail waiting. |
| 503 | `unavailable`, `busy` | Try again later. |

There is **no idempotency key**. If a request times out you can't tell whether it was taken, and sending it
again may deliver twice. Check `jkbase mail log` when that matters.

After a `202`, a temporary delivery failure is retried with growing gaps for 24 hours, then given up.

## SMTP from your app

A server or function can submit mail to `172.16.0.1`, port 587. There is no TLS on this hop and no password:
the platform knows your VM. It only works from inside your project's VM, once the project can send.

```js
import nodemailer from "nodemailer";

const smtp = nodemailer.createTransport({ host: "172.16.0.1", port: 587, secure: false, ignoreTLS: true });
await smtp.sendMail({ from: "hello@example.com", to: "ada@example.org", subject: "Hi", text: "Hello." });
```

- `From` must be on your verified domain.
- For marketing, set the headers `Jkbase-Mail-Stream: marketing` and `Jkbase-Mail-List: <list>`. They are
  removed before sending.
- If your library insists on logging in, use `AUTH PLAIN` with any user name and a sending key of the same
  project as the password.
- Success is `250 queued as <id> <message id>`. `451`/`452` mean try later; `550`, `552` and `554` mean it
  won't be taken as it is.
- One connection carries up to 50 messages and lasts up to 10 minutes; a VM may hold 8 at once.

## Streams

Each kind of mail has its own cap, reputation and pause, so a newsletter problem doesn't stop your password
resets.

**Transactional** (default) is mail a person expects because of something they did. It takes no `list`. A
large batch of identical messages on this stream is flagged to the operator.

**Marketing** is everything you send to a list:

- `list` is required: 1 to 32 of `a-z`, `0-9`, `-`, `_`, for example `newsletter`.
- One recipient per send, so make one call per person.
- jkbase adds one-click unsubscribe headers and hosts the unsubscribe page. You don't build anything.
- A person can leave one list or all of yours. Later sends to them are refused as `unsubscribed`.
- The page offers an Undo for 10 minutes, and a way to subscribe again that is confirmed by email. Only the
  recipient can undo an unsubscribe, not you.

Getting consent is your job: the operator asks about it before approving you.

## Daily caps and warm-up

Caps are per project, per stream, counted in **recipients** per UTC day.

- Every stream starts at 200 a day.
- An operator can raise the project's ceiling (`mail_sent_per_day`, see [quotas](quotas.md)). The cap then
  starts at 200 and doubles after each clean week until it reaches the ceiling.
- A pause for bounces or complaints starts the warm-up over.

## Bounces, complaints and suppression

A permanent bounce or a spam complaint puts the address on your project's **suppression list**, and later
sends to it are refused. Temporary bounces don't.

```bash
jkbase mail suppression list
jkbase mail suppression remove ada@example.org   # bounces only
```

You can lift a bounce (console: **Send again**) once you know the address works. Only an operator can lift a
complaint.

## Pauses

Each stream is paused automatically when, over the last 7 days and at least 100 recipients, hard bounces
pass 3% or complaints pass 0.08%. An operator can also pause a stream, a project or all sending. Only an
operator unpauses; fix the cause, then ask.

## Seeing what happened

```bash
jkbase mail log              # the last 50 sends
jkbase mail log --failed
```

The log shows sender, recipients, stream, state, bounces and complaints for 30 days; no subjects or bodies.
The console shows recent failures.

Your app can also poll for events (there is **no webhook**):

```
GET https://api.jkbase.app/projects/my-app/mail/events?after=0&limit=100
```

It takes your account's API token, not a sending key. Each event has `seq`, `at`, `kind` (`delivered`,
`bounced`, `complained`, `unsubscribed`, `unsubscribe_undone`, `resubscribed`), `stream` and `address`, and
`send_id` or `list` where they apply. Pass the last `seq` you saw as `after`. `limit` is at most 1000.
Events are kept 30 days, up to 10,000 per project.

## Limits

| What | Limit |
|---|---|
| Message size | 10 MiB |
| HTTP request body | 15 MiB |
| Recipients per message | 50 (marketing: 1) |
| Messages per minute, per project | 20 |
| Recipients per day, per stream | 200, until raised and warmed up |
| Mail waiting to go out or in, per project | 256 MiB by default |
| Extra headers | 50 |
| Requests in flight per account | 16 |
| Mail domains per project / per account | 5 / 10 |
| Sending keys per project | 25 |

Mail has no price of its own. Its bytes (message size times recipients) count toward the project's monthly
bandwidth, and sending stops when that is used up ([quotas](quotas.md)).

## What isn't there

- No webhooks for delivery events; `[mail.events]` in `jkbase.toml` is refused at deploy.
- No idempotency keys, scheduled sends, templates, or open and click tracking.
- No attachment field in the JSON API; use `raw`.
- No `personal` stream for apps: that one belongs to mailboxes.
