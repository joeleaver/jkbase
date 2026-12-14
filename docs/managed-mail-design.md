# jkbase — managed mail design (inbound to apps + outbound transactional)

> Status: **design, not built.** Nothing in this doc exists in the tree, except the egress hole in
> §2, which exists today. Proposed decisions are marked **(D#)** and collected in §11 for Joe's
> sign-off. Threat-model invariants are **P0-MAIL-#**.
> Siblings: `docs/managed-turn-design.md` (branch `docs/managed-turn-design`; the "sandboxed host
> process next to jkbase-server" model reused here), `docs/managed-rhypedb-p3-design.md` (per-project
> host-held signing keys, the DKIM key model), `docs/wildcard-domains.md` (CNAME delegation, the DNS
> indirection model), `docs/smarter-l4-limiting-design.md` (absolute caps over ratio clamps).
> Threat model: **all tenants untrusted, and so is everyone who sends them mail.** Outbound mail is
> a service that sends messages *from the platform's reputation* to addresses *the tenant chooses*;
> inbound mail is the platform parsing protocol input *from anyone on the internet*. Every
> load-bearing decision below bounds one of those two.

---

## 1. Summary

Two products, shipped together, sharing one host-side process (`jkbase-mail`):

- **Inbound to apps.** Mail sent to `anything@app.example.com` reaches the tenant's app as a signed
  HTTP POST to a path the project chooses, through the normal proxy and wake path. jkbase is the MX
  and checks SPF, DKIM, DMARC and ARC. The tenant gets the raw message and the authentication results;
  it does the MIME parsing in its own VM.
- **Outbound transactional.** A tenant app sends with an HTTPS API (`mail.{domain}`) or plain SMTP
  submission on the host gateway (`172.16.0.1:587`, for apps that already speak SMTP). jkbase checks
  the sender domain, caps, suppression list and per-project reputation, queues durably, and hands
  the message to a **pluggable delivery backend**. The first backend is **Amazon SES**, with one SES
  *tenant* per jkbase project.

```js
// Tenant backend:
await fetch("https://mail.jkbase.app/v1/send", {
  method: "POST",
  headers: { authorization: `Bearer ${process.env.JKBASE_MAIL_KEY}` },   // jkmk_…
  body: JSON.stringify({
    from: "Acme <noreply@acme.example>",
    to: ["user@gmail.com"],
    subject: "Reset your password",
    text: "…", html: "…",
  }),
});
// → 202 { "id": "msg_…" }   later: POST to the project's [mail.events] route: delivered / bounced / complained
```

**Mailboxes (IMAP/JMAP) are out of scope.** See §2.2 and (D1).

### 1.1 Why a host-side service and not "run Postfix in a tenant VM"

- **Inbound can't be routed per tenant at L4.** SMTP has no `Host` header, and senders don't send
  SNI before STARTTLS in practice. The connection only names its tenant at `RCPT TO`, after it is
  accepted. One public :25 must be terminated by the host and dispatched per recipient domain.
- **Outbound from a VM means outbound from the platform IP.** Every tenant shares the host's IP.
  One tenant's spam lists it, and every other tenant's mail stops. Reputation has to be held, metered
  and isolated by the platform.
- **Scale-to-zero.** A mail server in a VM keeps the VM awake. Inbound delivery as an HTTP POST
  reuses the wake path that already exists.

### 1.2 Why a delivery backend (SES) and not direct-to-MX from the host

- **IP reputation.** The prod host is one IPv4 in an OVH range, and OVH ranges start with poor
  reputation. Direct delivery to Gmail and Outlook from it would land in spam however well it is
  configured. SES has warmed, monitored pools and the mailbox-provider relationships.
- **Operations.** No PTR records, IP warm-up, blocklist monitoring or feedback-loop registrations in
  v1.
- **It stays pluggable.** jkbase owns the API, keys, DNS, suppression, metering and abuse policy.
  The backend only delivers. A `DirectMx` backend can come later, once there are dedicated IPs and a
  track record (§10). Same principle as the no-S3-assumption rule: a vendor is one backend, never a
  foundation.

### 1.3 Why SES and not another provider (as of 2026-12)

| | SES | Postmark | Resend | Cloudflare Email Service |
|---|---|---|---|---|
| Per-tenant reputation isolation in one account | **Yes: SES Tenants (Aug 2025), auto-pause per tenant** | One "server" per customer; account-level standing still shared | Not documented | Not documented |
| Platform sending for its customers | Allowed; you answer for them | Supported, with their vetting checklist | Terms silent | — |
| Bring-your-own DKIM key | Yes (BYODKIM) | No (as far as known) | No (as far as known) | — |
| HIPAA BAA | Yes (AWS BAA) | Believed no | Unknown | Unknown |
| Price | ~$0.10 / 1k | ~$1.15–1.50 / 1k | ~$0.40 / 1k at Pro | Beta |
| Maturity | GA, long-running | GA | GA | Public beta since 2026-04 |

SES Tenants is the deciding feature. It answers the worst outbound risk: one bad tenant gets the
platform's whole account paused. A message is tagged with `TenantName` on the v2 API (or an
`X-SES-TENANT` header on SMTP). With the *Standard* reputation policy, SES pauses only that tenant on
a high-impact finding. jkbase still enforces its own stricter thresholds first (§4(f)). SES is then
the second line, not the only one.

To check during the spike (S1):
- the tenants-per-account limit (reported 10,000, adjustable);
- Tenants availability in the chosen region (D12);
- per-tenant suppression lists (reported June 2026, not confirmed on an AWS page), and turning off
  account-level suppression per configuration set (§4(e));
- whether SES refuses a send whose From identity isn't associated with the sending tenant (§4(d));
- precedence between an `X-SES-TENANT` header and the API's `TenantName`;
- that BYODKIM verification and custom MAIL FROM both work through a CNAME chain (§4(c));
- BYODKIM key sizes accepted.

## 2. Scope

### 2.1 Step zero: close the existing SMTP egress hole (independent of everything else)

`tools/setup-bridge.sh:74-75` ACCEPTs **all** forwarded traffic from `jkbr0` to the uplink, and the
only FORWARD drops are link-local (`:66-67`) and IPv6. So **any tenant VM can open TCP/25 to any MX
on the internet today** and send mail from the prod IP. That is a working spam path now, before any
mail feature exists, and it is the exact reason Heroku, Fly, Vercel and most clouds block port 25.

Fix: a FORWARD DROP for `-i jkbr0 -p tcp --dport 25`, inserted above the uplink ACCEPT, in
`setup-bridge.sh` and on prod (**P0-MAIL-1**). Ports 465 and 587 stay open: those are authenticated
submission to a provider the tenant has its own account with (their SES, Gmail, Postmark…), which
is the tenant's reputation, not ours. This should ship as its own small PR ahead of the rest (D0).

Before shipping, check prod conntrack or flow logs for any current legitimate :25 egress (a tenant
running its own outbound MTA), so we can tell them before it breaks.

### 2.2 Non-goals (v1)

- **Mailboxes: IMAP, JMAP, POP3, webmail.** A whole product. If it ever happens, it should be built
  on Stalwart (Rust, IMAP4rev2 and JMAP). Its multi-tenancy is Enterprise-only under SELv2 (May 2026),
  priced by mailbox count, which allows hosting tenants but not reselling the software. That's a
  separate decision for later (§10).
- **Marketing and bulk mail.** Transactional only in v1: resets, receipts, notifications,
  replies. No list management. Bulk needs RFC 8058 one-click unsubscribe and a different abuse
  posture. The SES acceptable-use review is also easier for a transactional-only platform.
- **Content spam filtering of inbound mail.** v1 gives the tenant authentication results and a
  connecting-IP reputation signal (§4(h)) and enforces DMARC `p=reject`. Content scoring (rspamd in
  a sandbox) is a later step.
- **Direct-to-MX delivery from the host.** Later backend (§10).
- **Public SMTP submission (:587 on the internet).** v1 submission is the HTTPS API from anywhere,
  plus SMTP on the host gateway for apps inside jkbase. Public 587 is a credential-stuffing target,
  so it waits until there's demand.

## 3. Topology & process model

```
                      internet
          ┌──────────────┼───────────────────────────────┐
          │ :25 (MX)     │ :443 mail.{domain}             │ SES events (SNS → HTTPS)
          ▼              ▼                                ▼
   systemd jkbase-smtp.socket      jkbase-proxy (reserved label `mail`)
          │ fd hand-off                   │ loopback
          ▼                               ▼
   ┌──────────────────── jkbase-mail (sandboxed host process) ───────────────────┐
   │ SMTP-in state machine │ HTTP send API │ VM submission :587 │ SES event intake │
   │            policy client ──── local socket ──── jkbase-server (policy,      │
   │                                                 keys, quotas, metering)     │
   │ spool: inbound queue / outbound queue (fsync'd before any 250 / 202)        │
   │ DeliveryBackend: Ses │ (DirectMx later) │ Capture (tests)                    │
   │ inbound dispatcher → signed POST → jkbase-proxy → wake → tenant app          │
   └──────────────────────────────────────────────────────────────────────────────┘
   tenant VM ──172.16.0.1:587 (source-IP identity, ebtables source guard)──┘
```

**(D4) A separate process, not in `jkbase-server`.** SMTP is untrusted protocol input from the whole
internet. It runs in its own process with seccomp, Landlock, no access to tenant disks or the
control-plane database, and a narrow local-socket protocol to `jkbase-server`. That protocol covers
looking up a recipient domain, identifying a gateway source IP, checking send policy, fetching DKIM
keys (only for host-side signing backends), metering and reporting events. This
is the model the TURN design uses for `jkbase-turn`. A crash or exploit in the SMTP parser then has
no tenant data within reach. Cost: one more supervised unit and an internal protocol. The object
store, by contrast, runs in-process, but it only takes SigV4-authenticated HTTP through the proxy.

Who owns what:

| `jkbase-server` (trusted control) | `jkbase-mail` (untrusted-input edge) |
|---|---|
| mail domain records, DKIM keys, mail keys (`jkmk_`) | SMTP-in, HTTP send API, VM submission |
| policy: approvals, caps, suppression, reputation, pause | spool and retries |
| metering and quota | backend calls (SES) |
| DNS answers for the delegated mail subzone (§4(c)) | inbound dispatch to tenant apps |

## 4. Design detail

### 4(a) Listeners

| Listener | Where | Notes |
|---|---|---|
| `:25` SMTP (MX) | public, all host IPv4s | a `jkbase-mail-smtp.socket` unit owned by **`jkbase-mail.service`**, not by jkbase-server (`take_listener` at `socket_activation.rs:194` lives in jkbase-server; jkbase-mail gets its own copy of the fd-adoption code). Upgrades of jkbase-mail then keep the listening socket. STARTTLS with the ACME cert for `mx.{domain}`. |
| `mail.{domain}:443` | through `jkbase-proxy` | new reserved label `mail` in `RESERVED_LABELS` (`jkbase-control/src/store/domains.rs:8`), and a routing branch beside `storage`/`auth` (`jkbase-proxy/src/lib.rs:629-659`). The proxy terminates TLS and forwards to loopback, as for the object store. |
| `172.16.0.1:587` SMTP submission | host gateway, guests only | a new line in the `JKRUNFW` INPUT allow-list (`tools/setup-bridge.sh:108-153`), **plus** the same `! -i jkbr0 … DROP` weak-host guard that 4230/4231 and :53 have, so the port isn't reachable from the uplink. The project is identified by source IP with the db-gateway lookup (`db_gateway.rs:323`), which the per-TAP ebtables source guard makes unforgeable. jkbase-mail has no store access, so the lookup goes over the local socket, and a **dedicated DB VM's address (`<p>.db`) is refused**: only app VMs submit mail. |

Reserved labels: add `mail`, `mx` and `m` to `RESERVED_LABELS`, so no project can take a name the
mail service uses.

Zero-bounce: the drain needs designing for jkbase-mail as its own unit (it isn't the proxy's drain).
An SMTP session in DATA when drain starts gets a grace period to finish. After that, a `421`
(temporary failure) is correct, and the sender retries. Spooled messages survive the restart by
construction (P0-MAIL-5).

### 4(b) The SMTP-in state machine (P0-MAIL-4)

Built on `smtp-proto` (Stalwart's protocol crate; check its licence, believed Apache-2.0/MIT) with
the policy around it written here:

- **Strict CRLF.** Reject bare LF and bare CR anywhere in commands and DATA. End of data is only
  `<CRLF>.<CRLF>`. This closes **SMTP smuggling** (the 2023 Postfix, Exim and Sendmail class, where
  an `<LF>.<LF>` that one hop treats as end-of-data hides a second message). It's the most important
  parser rule here.
- **Limits:** line ≤ 1000 octets (RFC 5321), message ≤ the per-domain cap (default 25 MiB, D9),
  advertised with `SIZE` and **enforced while DATA streams** (abort with `552` at the cap, not after
  reading it all), ≤ 100 RCPT, header count and size limits, command and idle timeouts (slow-loris),
  connections per source IP, and a global concurrency cap.
- **Global spool cap.** The spool shares a disk with VM data, so beside the per-project quota there
  is a host-wide ceiling on spooled bytes (inbound and outbound together). At the ceiling, new
  inbound gets `452` and new outbound gets `503`/`452`, never a disk-full host.
- **Strip forged results.** Any incoming `Authentication-Results` header carrying our authserv-id
  (`mx.{domain}`) is removed before we add ours (RFC 8601 §5), so a sender can't forge `dkim=pass`
  for a tenant that reads the message rather than our header.
- **RCPT-time decisions (P0-MAIL-3).** Unknown domain → `550` (we are not an open relay). Domain
  known but the local part not accepted by the project's recipient rule → `550` there and then.
  **Never accept and bounce later**, which would make jkbase a backscatter source. A project whose
  inbound quota or queue is full → `452`, so the sender queues on their side.
- **Pipelining** allowed (RFC 2920) but with bounded buffering. `CHUNKING`/`BDAT` off in v1. `SMTPUTF8`
  on (international addresses are real), `8BITMIME` on. No `VRFY`/`EXPN`.
- **250 only after fsync (P0-MAIL-5).** The message and its envelope are on disk, fsync'd, before
  the reply. Once we answer `250`, losing the message is the one unacceptable failure.

### 4(c) Domains, DNS and DKIM

A mail domain is a custom domain the project has already verified (`_jkbase-challenge` TXT,
`jkbase-control/src/api/dns.rs:5-8`), plus a mail enablement. `jkbase mail domain add acme.example`
prints the records to publish (`dom-xyz` is a per-mail-domain id, not per project):

```
acme.example.                MX     10 mx.jkbase.app.                  (inbound only)
jk1._domainkey.acme.example. CNAME  jk1.dom-xyz.dkim.m.jkbase.app.      (outbound)
jk2._domainkey.acme.example. CNAME  jk2.dom-xyz.dkim.m.jkbase.app.      (outbound, for rotation)
bounce.acme.example.         CNAME  dom-xyz.bounce.m.jkbase.app.        (outbound)
_dmarc.acme.example.         TXT    "v=DMARC1; p=none; rua=mailto:…"    (recommended)
```

**No apex SPF record.** SPF is evaluated on the envelope MAIL FROM domain, which is always
`bounce.acme.example`, and that gets its SPF through the CNAME. Asking for an apex `v=spf1` record
would give a tenant who already has one (Google Workspace, say) two SPF records, which is a permerror
that breaks their existing mail. If a tenant also sends as `acme.example` from elsewhere, their own
apex record is unaffected.

**(D6) Every outbound record is a CNAME into a zone jkbase controls.** The tenant publishes them
once. Afterwards jkbase can rotate DKIM keys, change the custom MAIL FROM's MX, or move to another
delivery backend by changing **its own** records, never by asking every tenant to edit their DNS.
That's the one decision here that would be prohibitively expensive to change later. (Without it,
tenants publish SES-specific `*.dkim.amazonses.com` CNAMEs, and switching providers means touching
every tenant's zone.)

- `dom-xyz.bounce.m.jkbase.app` has `MX 10 feedback-smtp.<region>.amazonses.com` and the TXT
  `v=spf1 include:amazonses.com -all` (plus our own IPs if `DirectMx` arrives), so SES's custom MAIL
  FROM works, and the Return-Path domain aligns (relaxed) with `acme.example` for DMARC. A CNAME at a
  non-apex name redirects every record type, so `bounce.acme.example` gets both.
- `jk1.dom-xyz.dkim.m.jkbase.app` holds the TXT `v=DKIM1; k=rsa; p=…` for the active key. `jk2`
  holds the next key, or nothing.
- **Bounce domain per mail domain, not per project.** A project with two mail domains has two bounce
  domains, and each From domain sends with its own, or SPF alignment fails for the second.

**Rotation uses the two pre-published selectors.** Receivers look up the selector named in the
signature, so a key can only move to a selector the tenant already has a CNAME for. To rotate from
`jk1` to `jk2`: publish the new key at `jk2` in our zone; once it resolves, switch the SES identity's
BYODKIM signing attributes to selector `jk2` (`PutEmailIdentityDkimSigningAttributes`); keep `jk1`
answering for a week so in-flight signatures still verify; then clear it. The next rotation goes back
to `jk1`. No tenant DNS change, ever.

**Who answers for `m.jkbase.app`? (D7)** jkbase's apex zone is on Cloudflare, where a `*.jkbase.app`
wildcard would otherwise answer these names. Two options:

1. **Delegate the subzone** `m.jkbase.app` with **two NS names** (`ns1.m.jkbase.app`,
   `ns2.m.jkbase.app`, with glue A records at Cloudflare since they sit inside the zone). Per RFC 2182
   they should be on separate hosts; on a single host that is met on paper only, and a host outage
   takes DKIM and bounce-domain lookups down with everything else. They spread across hosts when HA
   lands. The delegation goes to a small **authoritative-only** DNS
   responder in `jkbase-server`. Every name above is under `m.`. It answers from the control store,
   so a key change is instant and there's no dependency on a DNS vendor. It needs response-rate
   limiting and minimal answers so it isn't an amplifier, and it's a second DNS service to run (beside
   the forwarder at `dns_forwarder.rs`). `hickory-server` covers the protocol.
2. **Write records through the DNS provider's API** (Cloudflare today, pluggable). No new public
   service, but every key mint or rotation depends on a vendor API and its rate limits, and the
   records live outside the control store.

Recommendation: **(1)**. It stays consistent with "the platform holds its own state", and the
authoritative answer set is tiny and fully determined by the control store.

**DKIM keys.** One RSA-2048 key per mail domain per selector (Ed25519 DKIM, RFC 8463, isn't verified
widely enough yet to sign with alone). Stored like the jkbase-Auth signing keys: a new
`MAIL_DKIM_KEYS` redb table keyed by mail domain, minted under the write lock, rotated between `jk1`
and `jk2` as above (the `AUTH_SIGNING_KEYS` pattern: `store/tables.rs:117`,
`store/auth_keys.rs:139` mint, `:201` rotate). **Who signs:** with the SES backend, SES signs (BYODKIM)
and jkbase does not, so messages carry one signature for the tenant's domain plus SES's own
`amazonses.com` one. `DirectMx` and `CaptureBackend` sign on the host with the same key, so the e2e
test checks a real signature. Unlike the jkbase-Auth key, **the
DKIM private key has to be given to the sending backend**: SES BYODKIM uploads it, so SES signs as
the tenant's domain. That's a stated deviation from "the private key never leaves the host". It goes
only to the delivery backend, over its API, and the same key works with `DirectMx` later. The
alternative, SES Easy DKIM (SES-generated keys), keeps the key at AWS only, but ties signing to SES.
With the CNAME indirection, either works. BYODKIM keeps jkbase as the owner of the key (D8).

SES domain identity: registering `acme.example` with BYODKIM is also what verifies the identity at
SES. Spike S1 must confirm SES follows the tenant's CNAME into our subzone when it checks the
selector.

### 4(d) Outbound: submission, policy, queue

**Submission paths.**
- `POST https://mail.{domain}/v1/send`, `Authorization: Bearer jkmk_…`. A project mail key, minted
  and revoked with the CLI and stored like object-store access keys (`ACCESS_KEYS` pattern,
  `store/tables.rs:56`), but hashed, since we never need to recompute a signature with it. JSON body,
  or `{"raw": "<base64 RFC 5322>", "to": [...]}` with the envelope recipients given explicitly.
- SMTP on `172.16.0.1:587` from inside the project's VMs. Identity is the source IP. `AUTH PLAIN`
  with the mail key is accepted and, if given, must match the source project. That way apps whose
  libraries insist on auth still work, and a key from project A can't send as B even inside B's VM
  (D5).

**Message construction.** JSON sends are built with a proper builder (`mail-builder`), and header
values containing CR or LF are rejected, which closes header injection. Raw sends (API `raw` or SMTP
DATA) are parsed with **one strict header parser** and normalised before policy runs:

- **Exactly one `From` header with exactly one mailbox**, and at most one `Sender` with one mailbox.
  Duplicate headers, group syntax, several mailboxes, or an address that only resolves after
  encoded-word or comment decoding are rejected. The From that policy checks must be the only From
  the provider or a mail client can see.
- **Every `X-SES-*` header is stripped** (`X-SES-TENANT`, `X-SES-CONFIGURATION-SET`,
  `X-SES-MESSAGE-TAGS`, the `X-SES-*-ARN` family…). SES acts on these, so a tenant could otherwise
  choose another project's tenant or configuration set. jkbase sets tenant and configuration set only
  through API parameters.
- **`Bcc` is stripped**, and the envelope recipients are passed explicitly as SES's `Destination`,
  so SES never falls back to reading recipients out of the headers.
- **Auto-replies:** jkbase can't know, for an arbitrary outbound send, who the "original sender" was,
  so this is guidance, not enforcement: the docs tell tenants to honour RFC 3834 (never auto-reply to
  mail that is itself `Auto-Submitted`, a bounce, or a list message, and reply only to the envelope
  sender jkbase passed in `Jkbase-Mail-From`). Auto-responder loops are still bounded by the send
  caps and the reputation gate.

**Policy, in order** (in `jkbase-server`, called over the local socket; any failure → 4xx/5xx to the
submitter, nothing queued):
1. The project has **outbound approved** (§4(f)) and is not paused.
2. The header `From` domain (and `Sender`, if present) is one of the project's verified, enabled
   mail domains, or a subdomain of one. The envelope MAIL FROM is **forced** to that domain's bounce
   domain. A project can never send as a domain it hasn't proven (**P0-MAIL-2**). This check is the
   only barrier: every project's domains are verified identities in the same SES account, so SES alone
   would let project A send as B (unless S1 shows Tenants refuse identities not associated with the
   sending tenant, which would be a second barrier, not a replacement).
3. Recipients ≤ 50 per message, and none on the project's suppression list.
4. Message size ≤ 10 MiB (D9).
5. Rate and volume caps (§4(f)) have room. Then reserve.

**Queue.** fsync'd spool, then `202` with the message id (P0-MAIL-5 applies to `202` exactly as to
`250`). Delivery workers call the backend with bounded concurrency. Backend temporary failure
(throttle, 5xx) → exponential backoff, up to 24 h, then fail with a `failed` event. The spool's
storage is (D10).

### 4(e) The delivery backend

```rust
#[async_trait]
pub trait DeliveryBackend: Send + Sync {
    /// Ensure the provider knows this project (SES: CreateTenant + config set + identity association).
    async fn ensure_tenant(&self, project: &ProjectId, domains: &[MailDomain]) -> Result<()>;
    /// Ensure the domain identity exists with our DKIM key and custom MAIL FROM.
    async fn ensure_identity(&self, project: &ProjectId, domain: &MailDomain, dkim: &DkimKey) -> Result<()>;
    /// Hand off one message. Ok = accepted by the provider (not delivered).
    async fn submit(&self, msg: &OutboundMessage) -> Result<ProviderMessageId, SubmitError>;
    /// Pause/resume a project at the provider (belt-and-braces with our own gate).
    async fn set_paused(&self, project: &ProjectId, paused: bool) -> Result<()>;
}
```

`SesBackend` uses `aws-sdk-sesv2`: `SendEmail` with `Content::Raw` and `TenantName = prj-…`, plus a
per-project configuration set whose event destination is an SNS topic. `CaptureBackend` stores
messages for tests and the on-box e2e. AWS credentials are an IAM user scoped to `ses:*` on the one
account and region, in a drop-in like the admin token. Region (D12).

**Events back (P0-MAIL-9).** SNS posts to `https://mail.{domain}/_provider/ses`. A valid SNS
signature only proves that *some* AWS topic sent the message: anyone can create a topic in their own
account and have AWS sign forged complaint events naming another project's messages, pushing that
project over the reputation gate. So jkbase-mail accepts an event only if **all** of these hold:

- `TopicArn` equals the one configured topic (our account id, our region, our topic name);
- `SignatureVersion` is `2` (SHA-256), and the signature verifies;
- `SigningCertURL` matches `^https://sns\.<region>\.amazonaws\.com/[^/?#]+\.pem$` exactly (anchored,
  not a substring), and the fetched cert is cached by URL;
- the `Timestamp` is within an hour, and the `MessageId` hasn't been processed (replay cache; an
  id is recorded only after its event is durably applied, so an SNS retry after a crash still lands);
- for `SubscriptionConfirmation`, the topic matches and `SubscribeURL` is `https` with host exactly
  `sns.<region>.amazonaws.com` (host check only; the path is SNS's) before we fetch it (otherwise
  it's an SSRF).

Header names are matched case-insensitively everywhere in this doc, and a header name with
whitespace before the colon is rejected, not normalised.

The project an event belongs to is found from the **stored provider message id** recorded at
submit, never from tags or headers in the event. Then: hard bounce → the project's suppression list.
Complaint → suppress, and count toward reputation. Delivery → metering and events. Every event is
also queued for the project's `[mail.events]` webhook (§4(g)).

**SES account-level suppression is turned off** on every configuration set (`SuppressionOptions`).
Otherwise one project's complaint puts the address on the account-wide list, and every other project
silently can't reach it. jkbase's per-project list replaces it (or SES's per-tenant list, if S1
confirms it).

### 4(f) Abuse controls (the outbound risk)

Outbound is **off by default**, and the gates are absolute caps, per `smarter-l4-limiting-design.md`:

- **Approval (D11).** A project's outbound starts `pending`. `jkbase mail outbound request` records
  what it's for; an admin approves (`jkbase mail outbound approve <project>`, admin token). This is
  the gate the SES production-access review will ask about. It can loosen later (approval after N
  days and a payment method, say), but v1 is manual.
- **Caps.** Per project: messages per day (default 200 after approval, raised by admin, like build
  minutes), messages per minute (burst 20), recipients per message (50). A warm-up schedule doubles
  the daily cap weekly up to the approved ceiling, while bounce and complaint rates stay clean.
- **Reputation gate.** Rolling 7-day rates per project, counted only once a project has sent ≥ 100
  messages: hard bounce > 3% **or** complaint > 0.08% → automatic **pause**, event to the owner,
  admin to unpause. That's deliberately inside SES's account-review thresholds (~5% / ~0.1%). SES
  Tenants' own auto-pause is the second line.
- **Kill switch.** `jkbase mail outbound pause <project>`, and a global pause for all outbound.
- **No content scanning in v1.** Transactional senders are small, approved and capped, so content
  scanning isn't worth its false positives yet. Revisit if abuse gets past the approval step.

### 4(g) Inbound dispatch to the app

```toml
[mail.inbound]
route = "/_jkbase/mail"          # path on this project's app the host POSTs to
recipients = ["support", "hello", "reply+*"]   # local parts accepted; "*" = catch-all

[mail.events]
route = "/_jkbase/mail-events"   # delivered / bounced / complained / failed for outbound
```

`[mail]` is a new optional section on `ProjectConfig` (`crates/jkbase-common/src/config/mod.rs`).
Domains aren't in the toml: they're managed by the CLI and console like custom domains, because
they need DNS verification.

The dispatcher sends `POST <route>` to the project through `jkbase-proxy` like any request, so a
hibernated app wakes. The request has:

- `Content-Type: message/rfc822`, with the **raw message, unparsed**, as the body.
- Headers: `Jkbase-Mail-From` (envelope), `Jkbase-Mail-To` (the one recipient; one POST per
  accepted recipient), `Jkbase-Mail-Id`, `Jkbase-Mail-Auth` (the `Authentication-Results` value),
  `Jkbase-Mail-Remote-Ip`, `Jkbase-Mail-Timestamp`, and **`Jkbase-Signature`**: HMAC-SHA256 over a
  canonical string of id, timestamp, envelope from, recipient, auth results, remote IP and the body's
  SHA-256, with a per-project secret injected as `JKBASE_MAIL_SIGNING_SECRET`. Every header the app
  might act on is covered. The app checks it (and rejects timestamps older than 5 minutes), so a
  forged POST from the internet to the same path is rejected. SDK helpers verify it.
- `route` must be a plain absolute path (no scheme, host, query, `..` or encoded separators). It is
  always dispatched to the project's own app, never to a URL.
- 2xx → delivered and the spool copy deleted. 4xx (except 408/429) → permanent failure, logged, no
  bounce to the sender (we already accepted it; backscatter rule). 5xx, 408, 429 or a timeout → retry
  with backoff for up to 3 days (D13), counted against the project's queued-bytes quota.

**The host does not parse MIME bodies (P0-MAIL-4).** DKIM and ARC verification need the headers and a
canonicalised body hash, which `mail-auth` (Stalwart's crate; check its licence) computes without
MIME parsing. Everything else (parts, attachments, charsets) is the tenant's code, in the tenant's
VM.

### 4(h) Inbound authentication and spam signals

- **SPF, DKIM, DMARC, ARC** verified with `mail-auth`. The result goes into `Authentication-Results`
  (RFC 8601), prepended to the message and copied to `Jkbase-Mail-Auth`.
- **DMARC `p=reject` failure → `550` at end of DATA** (unless a trusted ARC chain says otherwise).
  `p=quarantine` → accept, marked in the results.
- **Connecting-IP reputation.** A DNSBL lookup tagged in a header, not a rejection, in v1. Trap:
  Spamhaus's public mirrors refuse queries from large shared resolvers, and their free terms exclude
  commercial use, which a hosting platform almost certainly is. So it's a paid DQS subscription, a
  different list, or no DNSBL in v1. An ops decision (D14).
- Content scoring: later (rspamd, sandboxed, §10).

### 4(i) Metering & quota

New hourly-bucket usage fields with `QuotaLimits` entries (`jkbase-control/src/store/quota.rs:47`)
and admin `jkbase quota --set-…` flags (`jkbase-cli/src/commands/quota.rs`):

| Resource | Default | Notes |
|---|---|---|
| `mail_sent` (messages) | 0 until approved, then 200/day → warm-up | the outbound cap |
| `mail_received` (messages) | 2,000/day | |
| `mail_queued_bytes` (inbound + outbound spool) | 256 MiB per project, plus the host-wide ceiling (§4(b)) | full → `452` |
| `mail_bytes` (in + out) | counted into the existing bandwidth quota | no new billing line |

### 4(j) Logging & retention

Delivery logs hold **envelope metadata only**: ids, envelope from and to, size, status, provider id,
timestamps. No subjects and no bodies. Kept 30 days. Message bodies are deleted from the spool
after delivery (inbound) or after the provider accepts them (outbound). This matters for PHI: if
Apex ever routes mail with PHI, the AWS BAA must be in place first, and nothing else in jkbase holds
the content (D15).

### 4(k) Tenant surface

- CLI: `jkbase mail domain add|list|verify|remove`, `jkbase mail key create|list|revoke`,
  `jkbase mail outbound request|status`, `jkbase mail log [--failed]`, `jkbase mail suppression
  list|remove`. Admin: `jkbase mail outbound approve|pause|unpause`, quota flags.
- Console: a Mail tab (domains with DNS-record status, keys, recent log, suppression list).
- SDK: `sdk/js` grows `sendMail()` and `verifyInboundSignature()`, zero dependencies like the rest.
- Docs page with the DNS records and a full worked example.

## 5. Threat model — invariants

- **P0-MAIL-1** No tenant VM can send SMTP to the internet on port 25. Outbound mail from jkbase IPs
  or reputation goes only through `jkbase-mail`'s policy gate.
- **P0-MAIL-2** A project can send only with a single header From in a domain it has verified and
  enabled; the envelope sender is always that domain's bounce domain; tenant-supplied provider
  control headers (`X-SES-*`) never reach the provider. Never an open relay.
- **P0-MAIL-3** Inbound mail is accepted only for recipients a project's rules accept, decided at
  RCPT time. jkbase never generates a bounce to an unauthenticated envelope sender (no backscatter).
- **P0-MAIL-4** SMTP input is parsed with strict CRLF framing and hard limits, in a sandboxed process
  with no tenant data within reach. The host never parses inbound MIME bodies.
- **P0-MAIL-5** `250`/`202` is sent only after the message is fsync'd. Loss after acceptance is a
  bug.
- **P0-MAIL-6** One project's sending can't pause another's: jkbase's per-project gate fires first,
  SES Tenants second, both scoped to the project.
- **P0-MAIL-7** Inbound POSTs are signed per project. A project's mail reaches only that project's
  app.
- **P0-MAIL-8** DKIM private keys leave the host only to the configured delivery backend, over its
  API.
- **P0-MAIL-9** Provider events are accepted only from jkbase's own configured topic, with a valid
  signature, fresh and not replayed, and are attributed to a project only by the stored provider
  message id.
- **P0-MAIL-10** Logs carry no message content.

## 6. What it reuses

- Socket activation and drain (`socket_activation.rs`, `tools/units/*.socket`) for `:25`.
- Reserved-label routing to a loopback service (`storage.`/`auth.` pattern).
- Source-IP project identity on the host gateway (`db_gateway.rs`, ebtables source guard).
- Per-project key storage, mint and rotation (`AUTH_SIGNING_KEYS`, `ensure_signing_key`).
- Domain verification (`_jkbase-challenge`) and CNAME delegation (wildcard domains).
- Hourly usage buckets, `QuotaLimits`, admin quota flags.
- ACME issuance for `mx.{domain}`.
- Substrate `ControlStore`/`BlobStore` for the spool, if (D10) picks it. It would be their first
  real user in the server.

## 7. Capacity (single host)

Transactional volumes are small. 1M messages a month is ~0.4/s average and ~50 KB each, so
bandwidth is negligible. The limits that matter are SES's account sending quota and rate (raised by
request after production access) and inbound spam volume on :25. Bots will connect within hours of
the MX going live. The per-IP connection caps, RCPT-time rejection and the DNSBL tag keep the cost
per junk connection near zero.

## 8. Testing

- **Unit:** the SMTP state machine (smuggling vectors: bare LF, `<LF>.<LF>`, `<CR>.<CR>`, mixed;
  oversized lines; pipelining floods; RCPT limits; `SIZE` enforced mid-DATA), policy (From alignment,
  subdomains, duplicate From/Sender, multi-mailbox From, encoded-word tricks, `X-SES-*` and `Bcc`
  stripping, suppression, caps, pause), DKIM rotation between `jk1`/`jk2`, SNS verification (real AWS
  test vectors, plus a validly signed message from a **foreign topic** that must be rejected, replays,
  and a hostile `SubscribeURL`), HMAC signing, forged `Authentication-Results` stripping.
- **Integration with `CaptureBackend`:** API send → queue → capture, with crash-restart mid-queue
  (nothing lost, nothing sent twice past the provider idempotency window).
- **On-box e2e (real microVM):** a test app with `[mail.inbound]`. Inject with `swaks` at `:25` →
  signed POST arrives, app verifies it. App sends via `172.16.0.1:587` and via the API →
  `CaptureBackend` has the DKIM-signed message. A tenant VM's direct `:25` egress is dropped.
- **SES spike (S1), against a real SES sandbox account:** tenant creation, BYODKIM through our CNAME
  subzone, custom MAIL FROM via CNAME, event delivery via SNS, auto-pause behaviour.
- **Adversarial review** before merge (CLAUDE.md: hardening work is reviewed adversarially),
  briefed with §5.

## 9. Implementation outline

| Step | Content | Lands as |
|---|---|---|
| M0 | Drop tenant `tcp/25` egress (§2.1) | own small PR, first |
| S1 | SES spike: confirm §1.3 and §4(c) assumptions | notes in this doc |
| M1 | Mail domains, DKIM keys, mail keys, authoritative subzone (D7), `jkbase mail domain/key` | PR |
| M2 | `jkbase-mail` process + unit, local-socket protocol, HTTP send API, policy, spool, `DeliveryBackend` + `SesBackend` + `CaptureBackend`, SNS events, suppression, reputation gate, approval flow, metering | PR (largest) |
| M3 | VM submission on `172.16.0.1:587` | PR |
| M4 | Inbound MX: socket-activated `:25`, SMTP-in, `mail-auth`, recipient rules, inbound spool, signed dispatch, `[mail.*]` config | PR |
| M5 | Console Mail tab, JS SDK, docs page | PR |
| M6 | Prod activation: SES production access (with this doc's §4(f) as the abuse statement), OVH firewall `:25` inbound, DNS (`mx`, `m.` delegation with glue), first tenant | ops |

M1 → M2 → M3 are sequential. M4 depends only on M1 and can run beside M2.

## 10. Later

- `DirectMx` backend: dedicated IPs, PTR, warm-up, FBL registrations, signing on the host.
- Content spam scoring for inbound (rspamd in a sandbox).
- Public submission on `:587`.
- Bulk mail with RFC 8058 unsubscribe.
- Mailboxes on Stalwart (licence decision first).

## 11. Decisions for Joe

| # | Decision | Recommendation |
|---|---|---|
| D0 | Block tenant tcp/25 egress now, as its own PR (465/587 stay open) | **Yes, ship first** |
| D1 | v1 scope: inbound-to-app + outbound transactional; no mailboxes, no bulk | **Yes** |
| D2 | Outbound through a pluggable `DeliveryBackend`; SES first, one SES tenant per project | **Yes** |
| D3 | Inbound delivered as a signed raw `message/rfc822` POST through the normal wake path | **Yes** |
| D4 | `jkbase-mail` as a separate sandboxed process (not inside jkbase-server) | **Yes** |
| D5 | VM submission on `172.16.0.1:587` with source-IP identity; AUTH optional but checked | **Yes** |
| D6 | All tenant outbound DNS records are CNAMEs into a jkbase-controlled zone | **Yes** |
| D7 | Serve that zone from a delegated authoritative responder in jkbase-server (vs. Cloudflare API) | **Delegated responder** |
| D8 | SES BYODKIM (jkbase-owned key given to SES) vs. SES Easy DKIM | **BYODKIM** |
| D9 | Size caps: 10 MiB outbound, 25 MiB inbound default | **Yes** |
| D10 | Spool on substrate `ControlStore` (redb) + `BlobStore` (local FS), vs. plain redb/files | **Substrate**, so HA has a path |
| D11 | Outbound needs manual admin approval per project in v1 | **Yes** |
| D12 | SES region: `ca-central-1` (near the OVH host) vs. `us-east-1` | **`ca-central-1`**, if S1 shows Tenants are available there |
| D13 | Inbound retry window to a down app: 3 days | **Yes** |
| D14 | DNSBL source for inbound IP reputation (Spamhaus's free terms exclude commercial use) | **No DNSBL in v1**; revisit with a paid DQS subscription once inbound volume shows a need |
| D15 | Mail content may carry PHI only after an AWS BAA covers the SES account | **Yes; no PHI before then** |
