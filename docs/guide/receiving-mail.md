# Receiving mail in your app

Mail sent to your domain is POSTed to a route of your app, one signed request per recipient.

This is for mail your **code** handles (support requests, replies, uploads by email). For addresses people
read, use [mailboxes](mailboxes.md). The project needs the operator's mail approval
([step 1 of sending mail](sending-mail.md#1-ask-for-mail)).

## A working example

`jkbase.toml`:

```toml
[project]
name = "my-app"

[servers.web]
source = "./server"
language = "bun"
port = 8080
health_check = { path = "/health", interval = "10s", timeout = "5s" }

[routes]
"/*" = { service = "server", name = "web" }

[mail.inbound]
route = "/_jkbase/mail"
recipients = ["support", "reply+*"]
```

`server/index.js`:

```js
import { createHash, createHmac, timingSafeEqual } from "node:crypto";

const SECRET = process.env.JKBASE_MAIL_SIGNING_SECRET;

function signatureOk(h, body) {
  const ts = h.get("jkbase-mail-timestamp") ?? "";
  if (!SECRET || !/^\d+$/.test(ts) || Math.abs(Date.now() / 1000 - Number(ts)) > 300) return false;
  const signed = ["jkbase-mail-v1", h.get("jkbase-mail-id"), ts, h.get("jkbase-mail-from"),
    h.get("jkbase-mail-to"), h.get("jkbase-mail-auth"), h.get("jkbase-mail-remote-ip"),
    createHash("sha256").update(body).digest("hex")].join("\n");
  const want = Buffer.from("v1=" + createHmac("sha256", SECRET).update(signed).digest("hex"));
  const got = Buffer.from(h.get("jkbase-signature") ?? "");
  return got.length === want.length && timingSafeEqual(got, want);
}

Bun.serve({
  port: Number(process.env.PORT ?? 8080),
  maxRequestBodySize: 30 * 1024 * 1024,
  async fetch(req) {
    const { pathname } = new URL(req.url);
    if (pathname === "/health") return new Response("ok");
    if (pathname !== "/_jkbase/mail" || req.method !== "POST") {
      return new Response("not found", { status: 404 });
    }

    const body = Buffer.from(await req.arrayBuffer());
    if (!signatureOk(req.headers, body)) return new Response("bad signature", { status: 401 });

    // `body` is the raw message. Store it or parse it with a MIME library before answering.
    console.log("mail for", req.headers.get("jkbase-mail-to"), body.length, "bytes");
    return new Response("ok");
  },
});
```

## Turning it on

1. Get the domain mail-ready: add and verify it as in [sending mail](sending-mail.md#2-add-your-domain).
   You don't need sending approval to receive.
2. Add `[mail.inbound]` and a route that reaches your handler, then `jkbase deploy`.
3. Point the domain's MX record at the platform, last:

   | Name | Type | Value |
   |---|---|---|
   | `example.com` | MX | `10 mx.jkbase.app` |

   On a self-hosted platform, `jkbase mail domain list` prints the value to use.

The MX record moves **all** of the domain's mail to jkbase. Addresses that neither a mailbox nor your app
takes are refused. To try it without touching your existing mail, use a subdomain.

## `[mail.inbound]`

| Key | Meaning |
|---|---|
| `route` | The path that gets the POST. Starts with `/`; letters, digits and `/ - _ . ~`; at most 256. |
| `recipients` | 1 to 50 local parts (before the `@`): exact (`support`), a prefix (`reply+*`), or `*` for all. Case doesn't matter. |

The patterns apply to every mail domain of the project. They take effect when a deploy commits, and a
rollback brings back the old ones.

## The request

The body is the message exactly as received (`Content-Type: message/rfc822`, not parsed).

| Header | Contains |
|---|---|
| `Jkbase-Mail-Id` | The message's ID; the same on every retry. |
| `Jkbase-Mail-From` | Envelope sender. Empty for bounce messages. |
| `Jkbase-Mail-To` | The one recipient this request is for. |
| `Jkbase-Mail-Auth` | SPF, DKIM and DMARC results (an `Authentication-Results` value). |
| `Jkbase-Mail-Remote-Ip` | The server that delivered it. |
| `Jkbase-Mail-Timestamp` | Unix seconds when this request was signed. |
| `Jkbase-Signature` | `v1=<hex>` |

It also carries `x-jkbase-trigger: mail`, which a request from outside can't: jkbase removes every `x-jkbase-*`
header from those. A hibernating app is woken for it.

The envelope sender is not proof of who wrote: check `Jkbase-Mail-Auth` before trusting a sender. Treat the
message itself as untrusted input.

### Checking the signature

**Always check it**: your route is as public as the rest of your app.

The secret is in `JKBASE_MAIL_SIGNING_SECRET`, set for your servers and functions by a deploy of a project
that takes mail. Use the string as it is as the HMAC key. The signature is HMAC-SHA256, in hex, over these
lines joined with `\n`:

```
jkbase-mail-v1
<Jkbase-Mail-Id>
<Jkbase-Mail-Timestamp>
<Jkbase-Mail-From>
<Jkbase-Mail-To>
<Jkbase-Mail-Auth>
<Jkbase-Mail-Remote-Ip>
<hex SHA-256 of the body>
```

Use the header values exactly as sent. Characters that can't go in a header, `%`, and spaces at either end
are percent-encoded: decode **after** checking. Reject a timestamp more than 300 seconds off.

## Answers and retries

| Your app answers | Then |
|---|---|
| `2xx` | Delivered. |
| `408`, `429`, `5xx`, no answer within 60 seconds, or unreachable | Retried, with growing gaps up to an hour, for 3 days. |
| Anything else, including redirects, `401`, `404` and `413` | Dropped at once. |

A dropped message produces **no bounce**: the sender was already told it was accepted. So a wrong route or a
broken signature check loses mail. Test before moving real mail here, and answer `503` when you can't handle
something yet.

A message can arrive more than once. Skip repeats by `Jkbase-Mail-Id` together with `Jkbase-Mail-To`.

## With mailboxes on the same domain

One domain can have both. A mailbox address or alias (including `name+anything`) goes to the mailbox, even
if your patterns also match it, `*` included. Every other address is checked against `[mail.inbound]`. A
message is never delivered to both for one recipient.

## Limits

| What | Limit |
|---|---|
| Message size | 25 MiB |
| Message size a **function** can take | 10 MiB (larger ones get `413` and are dropped) |
| Messages received per day, per project | 2000 by default ([quotas](quotas.md)); over it, senders are asked to retry |
| Mail waiting, in and out | 256 MiB per project by default |
| Time to answer | 60 seconds |
| `recipients` patterns | 50 |

For large messages use a server, and raise your framework's body limit to match. Received mail has no price
of its own.

## What isn't there

- No parsing: you get the raw message.
- No bounce or auto-reply from the platform when your app drops a message.
- No log of received mail in the CLI or console; keep your own.
