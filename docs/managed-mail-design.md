# jkbase — managed mail design (inbound to apps, outbound transactional + marketing, mailboxes)

> Status: **design, not built**, except step zero (§2.1, shipped in PR #150). Decisions are marked
> **(D#)**; §11 records what Joe decided on 2026-12-14. Phase 2 (mailboxes, §12) has its own open
> decisions (**MB#**). Threat-model invariants are **P0-MAIL-#**.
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

Phase 1 is two products sharing one host-side process (`jkbase-mail`); Phase 2 adds mailboxes (§12):

- **Inbound to apps.** Mail sent to `anything@app.example.com` reaches the tenant's app as a signed
  HTTP POST to a path the project chooses, through the normal proxy and wake path. jkbase is the MX
  and checks SPF, DKIM, DMARC and ARC. The tenant gets the raw message and the authentication results;
  it does the MIME parsing in its own VM.
- **Outbound, transactional and marketing.** A tenant app sends with an HTTPS API (`mail.{domain}`) or plain SMTP
  submission on the host gateway (`172.16.0.1:587`, for apps that already speak SMTP). jkbase checks
  the sender domain, caps, suppression list and per-project reputation, queues durably, and hands
  the message to a **pluggable delivery backend**. The first backend is **Amazon SES**, with one SES
  *tenant* per jkbase project per stream. Marketing mail (newsletters to opted-in lists) rides a separate stream
  with enforced one-click unsubscribe (§4(l)). Bulk mail to non-opted-in recipients is never allowed.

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

**Mailboxes (IMAP/JMAP) are Phase 2**, one Stalwart instance per project in its own microVM (§12).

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
| Price | ~$0.10 / 1k | ~$1.15–1.50 / 1k | ~$0.40 / 1k at Pro | Beta |
| Maturity | GA, long-running | GA | GA | Public beta since 2026-04 |

SES Tenants is the deciding feature. It answers the worst outbound risk: one bad tenant gets the
platform's whole account paused. A message is tagged with `TenantName` on the v2 API (or an
`X-SES-TENANT` header on SMTP). With the *Standard* reputation policy, SES pauses only that tenant on
a high-impact finding. jkbase still enforces its own stricter thresholds first (§4(f)). SES is then
the second line, not the only one.

**S1 results (2026-12-14, account 315720995216, `ca-central-1`, SES sandbox).** Run with a stand-in
tenant domain whose records were CNAMEs into `m.jkbase.app`, exactly as §4(c) specifies. Everything
was torn down afterwards.

- **The CNAME model (D6) works.** SES verified the BYODKIM key and the custom MAIL FROM through the
  tenant's CNAMEs to our records (verified in about 3 minutes). Received copies carried
  `DKIM-Signature d=<tenant domain> s=jk1` with our key, plus SES's own `amazonses.com` signature.
  Return-Path was `<id>@bounce.<tenant domain>`, and SPF passed through the CNAME.
- **DKIM covers `List-Unsubscribe` and `List-Unsubscribe-Post`** (both signatures' `h=`), so
  one-click unsubscribe (§4(l)) qualifies at Gmail.
- **Tenants are available in `ca-central-1`** (D12 settled). The account quota is 10,000 tenants, and
  the same for identities and configuration sets. **One identity can belong to two tenants**, so two
  tenants per project (one per stream) work.
- **SES enforces tenant membership.** A send naming a tenant is refused (`AccessDeniedException`) if
  the From identity or the configuration set isn't associated with that tenant.
- **`X-SES-TENANT` in a raw message takes effect when the API call names no tenant; the API's
  `TenantName` wins when both are present.** So jkbase strips `X-SES-*` (P0-MAIL-2) and always sets
  `TenantName`. A missing `TenantName` would let a tenant pick another tenant by header.
- **SES rewrites the From header to `FromEmailAddress` on raw sends when that's given.** No spoofing
  results from it, but it means SES isn't a check on the header From. jkbase validates the header From
  itself (P0-MAIL-2) and never passes a `FromEmailAddress` that differs from it.
- **Suppression:** a configuration set accepts `SuppressedReasons=[]`, which turns off account-level
  suppression for it. SES also keeps a **per-tenant suppression list** (`put-tenant-suppression-attributes`,
  scope `TENANT`).
- **Reputation:** each tenant gets the AWS-managed `standard` reputation policy by default (others:
  `none`, `strict`). `set_paused` maps to `update-reputation-entity-customer-managed-status`.
  Auto-pause itself wasn't triggered (it needs real complaint volume).
- **Events** carry the tenant as the `ses:tenant` tag, beside `ses:configuration-set`.
- **Key sizes:** creating an identity accepted RSA 1024, 2048, 3072 and 4096 keys. AWS documents only
  1024 and 2048 for signing, so jkbase uses 2048.
- **Receiving** exists in `ca-central-1` (the spike used it to capture messages). jkbase's own MX
  stays the inbound path (§4(b)).
- **Separate zone candidate:** Joe's `jkhost.app` zone is on the same Cloudflare account. It could host
  the mail records instead of `m.jkbase.app`, so the DNS token never touches `jkbase.app` (§4(c)).

## 2. Scope

### 2.1 Step zero: close the existing SMTP egress hole (independent of everything else)

`tools/setup-bridge.sh:74-75` ACCEPTs **all** forwarded traffic from `jkbr0` to the uplink, and the
only FORWARD drops are link-local (`:66-67`) and IPv6. So **any tenant VM can open TCP/25 to any MX
on the internet today** and send mail from the prod IP. That is a working spam path now, before any
mail feature exists, and it is the exact reason Heroku, Fly, Vercel and most clouds block port 25.

**Shipped 2026-12-14 (PR #150, live on prod):** `setup-bridge.sh` REJECTs (TCP reset) `tcp/25`
from `jkbr0` at the top of FORWARD (**P0-MAIL-1**), with a netns CI test
(`tools/setup-bridge.test.sh`). Ports 465 and 587 stay open: those are authenticated submission to
a provider the tenant has its own account with (their SES, Gmail, Postmark…), which is the tenant's
reputation, not ours. Prod had no open :25 connections from tenants when it shipped.

### 2.2 What is in scope, and in which phase

- **Phase 1:** inbound to apps (§4(g)), outbound **transactional** and **marketing** mail (§4(l)).
- **Phase 2:** **mailboxes** (IMAP/JMAP, submission for mail clients), §12. Outbound from mailboxes
  goes through the same Phase 1 policy gate and backend.

### 2.3 Non-goals

- **Bulk mail, ever.** Defined here as mail to recipients who didn't ask the sender for it: bought,
  rented, scraped, shared or "co-registered" lists, and cold outreach. Newsletters and marketing to
  people who opted in to *that sender* are allowed (§4(l)); bulk is not, and the ToS says so.
- **Content spam filtering of inbound mail to apps.** Phase 1 gives the tenant authentication
  results and enforces DMARC `p=reject`. No DNSBL (D14). Content scoring later uses open-source
  filtering: rspamd (which includes a Bayesian classifier) or, for mailboxes, Stalwart's built-in
  filter, which also learns per mailbox (§12).
- **PHI.** No BAA will be signed. The ToS says mail through jkbase must not carry protected health
  information (D15).
- **Direct-to-MX delivery from the host.** Later backend (§10).
- **Public SMTP submission (:587 on the internet).** v1 submission is the HTTPS API from anywhere,
  plus SMTP on the host gateway for apps inside jkbase. Public 587 is a credential-stuffing target,
  so it waits until there's demand.

## 3. Topology & process model

```
                      internet
          ┌──────────────┼───────────────────────────────┐
          │ :25 (MX)     │ :443 mail.{domain}             │ SES events (SNS → SQS, pulled)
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
| the Cloudflare reconciler for `m.jkbase.app` (§4(c)) | inbound dispatch to tenant apps |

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

**Who answers for `m.jkbase.app`? (D7, decided: Cloudflare.)** jkbase doesn't serve public DNS
until it runs on more than one physical box, since a single-host DNS server is redundant on paper
only. The records under `m.jkbase.app` are written to the existing `jkbase.app` zone on Cloudflare
through its API:

- **The control store stays the source of truth.** A `DnsProvider` trait (`ensure_records` /
  `delete_records` for a set of names) with a `CloudflareDns` implementation, driven by a
  **reconciler**: on every mint, rotation or removal, and on a periodic sweep, it makes Cloudflare
  match the control store (create, update, delete; idempotent). A record deleted by hand at
  Cloudflare comes back; a record for a removed domain goes away. The desired set includes a
  retiring selector's record until its grace week ends, so the sweep never deletes `jk1` while
  in-flight signatures still need it.
- **Blast radius.** Cloudflare can't scope a token below a zone, and a `jkbase.app` DNS-edit token
  could repoint `api.`, the apex or ACME records for the whole platform. So: only `jkbase-server`
  holds it, never the sandboxed `jkbase-mail`; and the reconciler refuses, in code, any create,
  update or delete whose name isn't under `m.jkbase.app`, and lists only records under it. "Under"
  is a DNS label-boundary match after normalising (lowercase, trailing dot stripped): the name is
  `m.jkbase.app` or ends in `.m.jkbase.app`, so `evilm.jkbase.app` fails. An update checks the
  existing record's name as well as the new one, so it can't move a record in or out. Moving
  `m.` to a zone of its own (a separate domain, or a Cloudflare subdomain zone if the plan allows)
  removes the risk; S1 checks the cost.
- **Explicit records beat the `*.jkbase.app` wildcard**, so names under `m.` resolve to what we wrote,
  not to the proxy.
- **Credential:** a Cloudflare API token scoped to *DNS edit on the `jkbase.app` zone only*, in a
  host drop-in like the admin token. Never another zone, never account-level.
- **Rate limits** (about 1,200 requests per 5 minutes) are far above the record churn here: a few
  records per domain at add, two per rotation.
- **Ordering:** a key rotation switches the SES signing selector only once the new record is visible
  at Cloudflare's public resolvers, not just accepted by the API, and once the zone's negative-cache
  TTL has passed since the record was created (a resolver that looked it up early may cache the
  NXDOMAIN).
- The trait keeps a delegated authoritative server possible once there's more than one box.

**DKIM keys.** One RSA-2048 key per mail domain per selector (Ed25519 DKIM, RFC 8463, isn't verified
widely enough yet to sign with alone). Stored like the jkbase-Auth signing keys: a new
`MAIL_DKIM_KEYS` redb table keyed by the mail domain's `dom-id`, minted under the write lock, rotated between `jk1`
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
SES. Spike S1 must confirm SES follows the tenant's CNAME to our record under `m.jkbase.app` when it
checks the selector.

**As built in M1 (where this section was ambiguous, the choice that holds up against hostile tenants):**

- **The guard is narrower than "under `m.`".** The reconciler, and `CloudflareDns` on its own,
  accept exactly two name shapes: `jk1|jk2.<dom-id>.dkim.<suffix>` and `<dom-id>.bounce.<suffix>`,
  where `<dom-id>` is `dom-` + 32 lowercase hex, matched label by label after normalising. Anything
  else (the apex of `m.`, `unsub.m.`, a third selector, an extra label) is neither listed, written
  nor deleted. M2b's `unsub.m.` MX must add its own shape to `MailDnsGuard` deliberately.
- **Two independent fences.** `CloudflareDns` checks every create's name, and fetches record `id`
  and checks its *current* name before an update or delete (so an id can't be used to reach a
  platform record), and lists only guarded names. The reconciler re-checks every name, and an
  update's existing name, before calling it. Record ids are validated before they reach a URL.
- **`DnsProvider` is list/create/update/delete**, not `ensure`/`delete`: the diff (one record per
  name and type; extras, stray types such as a CNAME at one of our names, and undesired records
  deleted; TXT compared by logical value so re-chunking isn't churn) lives in pure, tested code
  (`jkbase-control/src/mail/dns.rs`). A pass does at most 200 writes, creates and updates first,
  and at most 50 deletes, so a bug or a corrupt store can't empty the zone in one go.
- **`dom-id` is random (128 bits) and never reused**, and DKIM keys are keyed by it, not by the
  domain. A re-added or taken-over domain gets a new `dom-id`, so a CNAME left in a former owner's
  zone never resolves to a key someone else controls.
- **The binding is re-derived on every read.** A mail domain counts only while its custom domain
  is an Active custom domain of the same project and tenant, and that project is still that
  tenant's. A row that fails this is never published and is garbage-collected by the reconciler.
  Removing the custom domain removes the mail domain at once; project teardown removes all of them.
- **Records are published only for verified domains** (the tenant's three CNAMEs resolved). Nothing
  for a merely added domain appears in our zone. M2 adds the next gate: publish (and register the
  SES identity) only once outbound is approved (D11).
- **A domain can be added, verified and rotated only by a mail-approved project** (MB2, §4(f)).
  The add checks it in the same write transaction as the rest; verify and rotate check it first.
- **Keys are minted at verify (jk1) and at rotation**, never at add, so adding domains costs no
  CPU. Keygen runs off the async runtime, at most two at a time platform-wide, and verify and rotate
  are rate-limited per tenant.
- **Caps:** 5 mail domains per project, 10 per tenant, 1,000 in all; 25 mail keys per project.
  The 1,000 counts only publishing (verified) rows and binds at verify, so adding without verifying
  can't fill it; a domain still pending after 7 days is collected (it has no key and no record yet).
- **Rotation clock.** A rotation is refused while a key is pending or the previous one is still
  retiring (so at most one rotation per grace week). The reconciler credits the pending key as
  visible only when the public resolver returns exactly its record, and promotes it an hour after
  that first sighting (the SOA minimum, i.e. the negative-cache TTL, is 1,800 s for both
  `jkbase.app` and `jkhost.app`). The old key's public half stays published for 7 days. **M2:** the
  SES signing selector must be switched (`PutEmailIdentityDkimSigningAttributes`) before
  `promote_dkim_pending` commits, so the store never names a selector SES isn't using.
- **Private keys** are stored as PKCS#8 DER (base64), host-only; they leave only for the delivery
  backend in M2 (P0-MAIL-8). The API never returns them.
- **The inbound MX line** (`MX 10 mx.{domain}`) is in the record list since M4, marked not
  required and "only with [mail.inbound]": a tenant who publishes it moves their domain's mail here.
- **Reserved labels `m`, `mail`, `mx`.** Once records exist under `m.jkbase.app`, `m` is an empty
  non-terminal and the `*.jkbase.app` wildcard no longer covers it, so a project named `m` would
  stop resolving. None of the three can be a project subdomain.
- **Server flags**, separate from the ACME DNS-01 credential: `--mail-dns-zone-id` and
  `--mail-dns-token-file` (both or neither; a file so the token never shows in `ps`),
  `--mail-dns-suffix` (default `m.{domain}`, so M6 can choose a zone of its own) and
  `--mail-ses-region`. Boot fails only on local misconfiguration (one flag without the other, an
  unreadable token file, a bad suffix); it never calls Cloudflare. The reconciler checks the zone
  contains the suffix before its first write and retries that with backoff, so a Cloudflare outage
  or a revoked token never stops the server; until it passes, nothing is published. Without the
  flags the reconciler still garbage-collects and retires keys but publishes nothing.
- **Deletes are budgeted by wall-clock time**: at most 50 per 10 minutes, however often tenant
  actions kick a pass, so even a store bug that reads as "no domains" drains the zone slowly.
  Kicked passes (of the reconciler and the provisioner) start at most once per 30 s, platform-wide.
- **An unreadable mail domain or DKIM row** is logged and skipped by every sweep and count, never
  collected; while one exists, the reconciler deletes nothing and the provisioner removes no
  identity. The mail loops run supervised: a panic is logged and the loop restarts with backoff.
- **Rows a newer binary wrote** (a custom domain with a kind or status this binary can't read) are
  neither published nor garbage-collected, so a rollback never destroys DKIM keys.
- **Before M6:** check prod has no project named `m`, `mail` or `mx` (the reservation only stops new
  ones; an existing one stops resolving once records exist under `m.`).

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
1. The project has **mail and outbound approved** (§4(f)) and is not paused.
2. The header `From` domain (and `Sender`, if present) is one of the project's verified, enabled
   mail domains, or a subdomain of one, and never a name under `m.{domain}` (jkbase's own
   `unsub.m.{domain}` identity is associated with every marketing tenant, so here SES is no second
   barrier for it). The envelope MAIL FROM is **forced** to that domain's bounce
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

**As built in M3 (submission on `172.16.0.1:587`; where this section and §3 left a choice, or the
build found a reason to differ):**

- **Where the code is.** `jkbase-mail/src/submission/` is the second `Handler` on M4's core
  (`mod.rs` the handler, `listener.rs` its limits and accept pool); `src/submit.rs` is the one
  submit path both it and `POST /v1/send` call (strict parse, `authorize`, spool, wake).
  Server side: `jkbase-control/src/store/mail_gateway.rs` (the address → app VM → project lookup,
  moved there from `db_gateway.rs`, which now re-exports it, and the sender `authorize` checks),
  `mail/peer.rs` (what a submission socket must be) and `mail/attest.rs` (the attestation socket
  and its tickets); the edge's half is `jkbase-mail/src/attest.rs`. The core gained what submission needs and the MX
  doesn't use: per-session handler state (`Handler::Conn`, returned by `connect` with a charge
  ticket for DATA bytes) and `AUTH PLAIN` (`auth_plain`, `auth`; the MX still answers `AUTH` `502`).
- **Identity, twice, read from the socket.** The edge never names an address. It passes the
  accepted socket itself to jkbase-server over `SCM_RIGHTS`, on `<policy socket>.attest` (one op
  byte, one fd, a JSON answer; the same `SO_PEERCRED` edge-uid gate and 0660 socket as the policy
  socket). The server takes the peer from the fd: it must be a socket (`fstat`), `AF_INET`/`SOCK_STREAM`/`IPPROTO_TCP`, not a listener, `TCP_INFO`
  `ESTABLISHED`, heard from lately (`TCP_INFO` `tcpi_last_data_recv`, the time since a data
  segment arrived or the handshake completed, at most 5 s), in the server's own network namespace
  (`SO_NETNS_COOKIE`; a kernel without it fails closed), `getsockname` exactly `172.16.0.1:587`,
  `getpeername` a host of `172.16.0.0/24` (not the network, broadcast or gateway). Anything else
  names nobody, logged. The server names the project only when exactly one allocation on this host
  holds the address (a stale row beside the live one names nobody), it is an app VM's, and the
  socket's last data arrived more than 1 s after that allocation took the address. Both times are
  the host's `CLOCK_MONOTONIC` (`jkbase-control/src/host_clock.rs`), the clock TCP's jiffies run
  on, which no wall-clock or NTP step moves: the arrival is read just before the `TCP_INFO`
  `getsockopt`, less `tcpi_last_data_recv` (so any delay only ages the data, and nothing the edge
  controls, such as the close of our copy, sits in between); the allocation's
  `VmAllocation::held_since` is stamped by `allocate_vm` and every `reassign_vm` with the writing
  host's id, boot id and monotonic ms. A stamp from this boot compares directly (a restart keeps the
  clock); one from an earlier boot of this host holds from 0 (every VM of that boot died with it);
  a row from before stamps holds from when the server started; one written on another host's clock
  (an HA move, stamped by the leader) names nobody until the address is allocated anew. That is
  what makes a held socket worthless: an address is freed only once its guest can't send
  (teardown reaps its Firecracker first; boot's orphan reaping deletes its TAP first, and keeps
  the slot if the TAP won't go), so data after the current holder's stamp is the current holder's,
  and a socket kept from a deleted VM can't be made to receive more (the address's next VM
  answers its 4-tuple with `RST`). Recording the allocation each connection was first attested
  under adds nothing: the edge chooses when to first ask, so the same arrival check is what
  refuses a kept socket then. Both ops apply it. At connect (`G`, before the banner: the
  handshake just completed) the project must also be able to send now. A DB VM (`<p>.db`), an
  unknown address or a project that can't send gets `554 5.7.1` in the banner and the session
  closes; a lost socket is `421 4.3.0`. For each message (`T`, as DATA ends: its last segment
  just arrived, and before the edge waits up to 30 s for parse budget) the socket is attested
  again and the server answers a ticket: 256 random bits, single use, 90 s, held in memory (4096
  at most, 32 per address so one live socket can't fill the book every project's sends share) and
  bound to the address and the allocation it then resolved to (project and `held_since`). A
  keyless `authorize` must redeem one (`gateway_ticket`; an address field is no longer read), and
  resolves the address again in its own transaction, which must name the same allocation (the
  same project allocated anew is another VM): that is the gate. A project the address no longer
  submits for is `550 5.7.1`. A keyless gateway send is recorded under the key id `smtp` (real ids are
  `JKMK` + hex, so it can't collide), and the worker's pre-send check counts it live; one sent with
  `AUTH` names its key and stops if that key is revoked, as an API send does.
- **Attestation runs off the runtime and never waits on a close.** Closing the server's copy of a
  passed socket can block for as long as its `SO_LINGER` says (unsent data, the edge's copy closed
  first: ours is the final close, `O_NONBLOCK` doesn't shorten it, and a peer advertising a zero
  window makes it the whole linger, possibly unbounded), and so can closing the Unix stream (the
  kernel closes descriptors sitting unread in it in the caller's thread). So reading a passed
  descriptor runs on 64 dedicated, detached threads, and every descriptor a connection brought
  (the passed sockets, the stream, the listener itself) is closed by `mail/release.rs`: a
  short-lived thread takes its own copy of the descriptor table (`unshare(CLONE_FILES)`), the
  worker closes its copies (not the final ones), and the thread exits; the kernel never lingers a
  close made by an exiting task, and the socket finishes its FIN as an orphan. So a hostile
  edge's lingering closes pin neither the runtime nor a worker, and attestation keeps answering
  everyone else. The control buffer takes `SCM_MAX_FD` descriptors, so the kernel never truncates
  it and closes the excess in our thread. The listener is a `std` one watched by the runtime, so
  an accepted connection is never registered there and no error path closes one on it. The
  server never sets options on a passed socket; they are the edge's too.
- **`AUTH PLAIN`**, advertised in EHLO, only after EHLO and outside a transaction, once. The
  password must look like a mail key (`535 5.7.8` otherwise, before any lookup) and must be one of
  the source project's (another project's, even the same tenant's, is `535`; `authorize` checks it
  again). The identity is ignored. A lookup error is `454 4.7.0`. No TLS (D5, §3): there is no
  certificate for `172.16.0.1`, and port isolation means no other VM sees the session.
- **Stream and list ride in headers**, since SMTP has no other place for them: `Jkbase-Mail-Stream`
  (`transactional` by default, or `marketing`) and `Jkbase-Mail-List`. Each may appear at most
  once (two are `554 5.6.0`); both are stripped by the existing `jkbase-*` rule before the provider
  sees the message. The envelope recipients are the RCPTs (≤ 50, `452 4.5.3` past it); each is
  checked as a mailbox at RCPT (`553 5.1.3`).
- **Replies.** `250 2.0.0 queued as <send id> <message id>` only after the spool's fsync
  (P0-MAIL-5). Refusals map from the gate: not approved, From not allowed, suppressed, unsubscribed
  `550 5.7.1`; paused, rate-limited, stream unavailable `451 4.7.1`; bad recipients `550 5.1.3`;
  too large `552 5.3.4`; a bad message `554 5.6.0`; queue full `452 4.3.1`; unavailable `451 4.3.0`.
- **What a VM can cost.** Per address: 8 sessions (`--submission-per-vm`), 512 in all
  (`--submission-max-connections`), and one store lookup per connect or `AUTH`, in that address's
  turn at the key gate the HTTP API uses (rate-limited per source, under the shared lookup cap).
  An address the server names nobody for is then turned away at accept (`421 4.7.1`), before a
  slot or a lookup, for 10 s: VMs whose projects can't send can't keep the pool busy with lookups
  that only refuse. Per tenant, once named: 32 sessions (`--submission-per-tenant`) from all its
  VMs, so no tenant's idle sessions fill the pool (`421 4.7.0` at its cap). A transaction (MAIL
  FROM to the end of DATA, or RSET) holds one of the tenant's 16 slots in the API's send pool
  (`451 4.7.0` at MAIL when they are taken), and DATA is charged there at twice what is read, so
  SMTP and HTTP share one per-tenant cap and one memory budget, and a tenant at its cap blocks only
  itself. Parse work takes the tenant's share of the API's parse budget once a message is whole;
  the spool counts against the one host ceiling. 60 s per command and per DATA read, 5 min per
  DATA, 10 min per session, 50 messages per session.
- **The sender is fixed for the session.** `authorize` resolves the address again per message
  and now answers the tenant with the project; a message whose address resolves to another
  project or tenant (the VM torn down and its address reused mid-session) has its reservation
  given back and is refused with `421 4.7.0`, and the session closes. Any `421` from the handler
  closes the session (RFC 5321 §3.8).
- **The socket is systemd's.** `tools/units/jkbase-mail-submission.socket` (`FreeBind`,
  `IPAddressAllow=172.16.0.0/24`, `IPAddressDeny=any`) passes `mail-submission` to
  `jkbase-mail.service`. The edge can't bind it itself: its unit's `IPAddressDeny` covers
  `172.16.0.0/12` and it has no capabilities. A socket unit's access list applies to the
  connections accepted on it, and the service's list doesn't apply to a passed socket (both
  checked with a scratch unit on systemd 259). The edge refuses to start with a passed socket it
  wasn't told to serve, and a socket-activated start with `--submission-hostname` but no socket
  fails. M3 also moved `Sockets=` into `[Service]`, where systemd reads it; in `[Unit]`, where M4
  had it, it was ignored with a warning (harmless: a socket whose `Service=` names the unit is
  passed to it on every start, which the same scratch unit showed).
- **Firewall.** `JKRUNFW` accepts `172.16.0.1:587` from the bridge, and the weak-host rule drops
  it from any other interface (`tools/setup-bridge.sh`; `setup-bridge.test.sh` proves a guest
  connects, an off-bridge source doesn't, and the rule is what stops it).
- **Proven on-box** (`build_orchestrator/onbox/mail_submission.rs`): a real microVM on `jkbr0`
  (`setup_tap`: bridge, port isolation, source guard) submits from its own Bun code; the send is
  its project's and reaches the backend with the directive header stripped; its own key is
  accepted, another project's refused; the same address as a DB VM's or nobody's is refused at the
  banner; and the host's own connection to `172.16.0.1:587` is dropped. The attestation there runs
  with the production rules (`PeerRules::submission`); the integration tests run it on loopback.
- **What attestation closes, and what it rests on.** A compromised edge can no longer send keyless
  as a project with no live connection, nor learn which project an address is (the server answers
  only for a socket it verified), nor keep a socket from a deleted VM to speak for whoever gets
  its address next. The server enforces the socket's kind, state, namespace and both
  addresses itself. It relies on the deployment for the rest, which is what makes such a socket
  unforgeable by the edge: systemd holds `172.16.0.1:587` (no `SO_REUSEPORT`, a port below 1024,
  and the edge has no capabilities, so it can't bind a second listener there); the edge unit's
  `IPAddressDeny` (`172.16.0.0/12`) and `RestrictNamespaces=yes` keep it from dialing a VM or
  building a namespace with its own `172.16.0.1`; the weak-host rule drops `:587` from anything
  but the bridge, so a host process's `IP_FREEBIND` connection never gets an accepted socket; the
  per-TAP source guard pins each VM to its address. **Residual:** the edge still holds every live
  session's plaintext (it can rewrite a message a VM submits, as that VM, while it is connected)
  and an SES send credential of its own.
- **Accepted trade-offs.** A refusal at connect closes at once, without the linger, so
  refused VMs can't hold accept slots. A project approved or unpaused within 10 s of a refusal
  waits out the rest of that window. A message whose session is cut off by drain while
  it spools may still be sent, and the client, seeing no `250`, may send it again: delivery is
  at least once.
- **Not done in M3:** installing the socket unit and adding the `--submission-*` flags to the
  unit's `ExecStart` (M6, with the rest of activation); the Stalwart `.mail` VM as a sender (§12).

### 4(e) The delivery backend

```rust
#[async_trait]
pub trait DeliveryBackend: Send + Sync {
    /// Ensure the provider knows this project's stream (SES: CreateTenant + config set + identity
    /// association). One provider tenant per (project, stream), so the streams pause apart.
    async fn ensure_tenant(&self, project: &ProjectId, stream: Stream, domains: &[MailDomain]) -> Result<()>;
    /// Ensure the domain identity exists with our DKIM key and custom MAIL FROM.
    async fn ensure_identity(&self, project: &ProjectId, domain: &MailDomain, dkim: &DkimKey) -> Result<()>;
    /// Hand off one message. Ok = accepted by the provider (not delivered).
    async fn submit(&self, msg: &OutboundMessage) -> Result<ProviderMessageId, SubmitError>;
    /// Pause/resume one stream of a project at the provider (belt-and-braces with our own gate).
    async fn set_paused(&self, project: &ProjectId, stream: Stream, paused: bool) -> Result<()>;
}
```

`SesBackend` uses `aws-sdk-sesv2`: `SendEmail` with `Content::Raw` and `TenantName = prj-…-tx` or `prj-…-mk` (one SES tenant
per project per stream, §4(l)), each with its own configuration set whose event destination is the
SNS topic. Both tenants are associated with the project's identities, and the marketing tenant
also with jkbase's `unsub.m.{domain}` identity, for re-subscribe confirmations (§4(l)). S1 confirms one identity can
belong to two tenants, and the tenant count stays well inside the per-account limit at two per project. `CaptureBackend` stores
messages for tests and the on-box e2e. AWS credentials are an IAM user scoped to `ses:*` on the one
account and region, in a drop-in like the admin token. Region (D12).

**Events back (P0-MAIL-9).** SES publishes to our SNS topic, which delivers to one SQS queue
(raw delivery off, so each message is the signed SNS envelope); jkbase-mail long-polls that queue
(`ReceiveMessage`, 20 s wait, up to 10 messages) with the send key, whose only other rights are
`DeleteMessage` and `ChangeMessageVisibility` on that queue. There is no public endpoint: a push
endpoint does a cert fetch, an RSA verify and a server call for anyone who posts, and no limit on
it could keep junk from making SNS give up on real events. SQS confirms its own subscription, so
the edge accepts only `Notification` envelopes. The queue policy admits only our topic, but the
edge still checks every envelope in full, as defence in depth. A valid SNS signature only proves that *some* AWS topic sent the message: anyone can create a topic in their own
account and have AWS sign forged complaint events naming another project's messages, pushing that
project over the reputation gate. So jkbase-mail accepts an event only if **all** of these hold:

- `TopicArn` equals the one configured topic (our account id, our region, our topic name);
- `SignatureVersion` is `2` (SHA-256), and the signature verifies;
- `SigningCertURL` matches `^https://sns\.<region>\.amazonaws\.com/[^/?#]+\.pem$` exactly (anchored,
  not a substring), and the fetched cert is cached by URL;
- the `Timestamp` is at most a day old (a message waits in the queue through retries, and may be
  redriven from the dead-letter queue) and at most an hour ahead, and the `MessageId` hasn't been
  processed (replay cache, kept two days; an id is recorded only after its event is durably
  applied, so a redelivery after a crash still lands).

Each message ends one of three ways: applied, already applied, or SES's setup notice → deleted
(an unknown provider id too, after a short grace); our side failed (server unreachable, cert fetch
failed) → held in hand, hidden and retried, or parked past its project's share (see "Our own
outage doesn't spend receives" in §4(f) "As built in M2"); anything else (signature, topic, cert
or age check failed, not a readable SES event, the server refused it) → logged as an error with
its SNS `MessageId` and left, so after five receives the redrive policy moves it to
`jkbase-mail-events-dlq` for the operator. The poller never spins: after a failed receive, or a
round with failures while our side looks down for everyone, it pauses 1–2 s, doubling to a minute, with jitter.

Header names are matched case-insensitively everywhere in this doc, and a header name with
whitespace before the colon is rejected, not normalised.

The project an event belongs to is found from the **stored provider message id** recorded at
submit, never from tags or headers in the event. Then: hard bounce → the project's suppression list.
Complaint → suppress, and count toward reputation. Delivery → metering and events. Every event is
also queued for the project's `[mail.events]` webhook (§4(g)). **Except jkbase's own re-subscribe
confirmations (§4(l)), which are jkbase's mail, not the project's, and invisible to the tenant on
every surface:** no `[mail.events]`, no delivery-log line (`jkbase mail log`, the console's recent
log), no metering or quota counter (`mail_sent`, `mail_bytes`, rate caps), no suppression-list entry.
They are logged and metered to jkbase alone. They count only toward the project's marketing
reputation gate and the confirmation cap; the one thing the tenant can see is the gate's outcome:
paused or not. The rates and totals shown to the tenant (`jkbase mail outbound status`, console)
are computed over its own sends only, so confirmations appear in no number it can poll; a pause
that confirmations caused says only that it "includes complaints on re-subscribe confirmations". A complaint or hard bounce on one only stops
further confirmations to that address. Otherwise the tenant would learn who asked to re-subscribe,
and a recipient who reported a confirmation would lose the project's password resets.

**SES account-level suppression is turned off** on every configuration set (`SuppressionOptions`).
Otherwise one project's complaint puts the address on the account-wide list, and every other project
silently can't reach it. jkbase's per-project list replaces it (or SES's per-tenant list, if S1
confirms it).

### 4(f) Abuse controls (the outbound risk)

Outbound is **off by default**, and the gates are absolute caps, per `smarter-l4-limiting-design.md`:

- **Mail approval (MB2, decided 2026-12-21; §12.4).** Every kind of managed mail needs a platform
  admin's approval of the project first: mail domains, inbound, outbound and, later, mailboxes. Two levels:
  admins decide which projects get mail at all; the tenant then sets it up. A tenant asks with
  `jkbase mail approval request --note "…"`, an admin grants it with `jkbase mail approval approve
  <project>` and takes it back with `… revoke <project>` (admin token; `queue` lists them). The row
  is bound to the project's owner like the outbound one, so a re-registered slug starts unapproved.
  Outbound approval (D11, below) is a separate, later step, and needs mail approval first: the
  outbound approve refuses without it, and every outbound gate reads both.
  - **Enforced in the store, in the same transaction as what it guards:** adding a mail domain;
    the inbound gate at RCPT, at reserve and at an unreserved accepted report; every outbound gate
    (send authorization, VM submission, the edge's spool re-check, the publishable DNS set, the
    provisioner's desired set). Verify and rotate check it in the API first. Deploys are never
    refused for it: without approval `[mail.inbound]` simply has no effect.
  - **Revoke stops everything and deletes nothing.** The row stays `revoked` (a tenant's request
    can't reopen it). Our DKIM and bounce records leave DNS on the next reconcile pass, and the
    provisioner tears down the SES tenant and identities, as when outbound approval is lost.
    Each gate takes it from its next decision: a send already authorized, or an inbound copy
    already being posted to the app, finishes. Sends are refused and spooled mail is dropped at
    the edge's re-check. New inbound gets
    `550 5.7.1` like a domain we don't host. Inbound the edge had already accepted (reserved
    before the revoke) is recorded and **held**, not dropped, and delivered if approval comes back
    within the retry window; mail the tenant no longer takes (`[mail.inbound]` removed, or the
    recipient dropped from it) still fails at once. Mail domains, DKIM keys, the outbound row (its state, `mail_id`,
    warm-up and pauses) and suppressions are all kept, so an approve restores everything under the
    same names, with no DNS change by the tenant. Two things still run: the 7-day sweep of mail
    domains that were never verified (verify is refused while revoked, so one mid-verification is
    lost and must be added again), and bounce and unsubscribe events to the project's event
    outbox, so its own suppression records stay true.
  - **Roll-forward only.** An older binary ignores mail approval: rolled back, a revoked project's
    inbound and (if outbound-approved) sends come back until the next upgrade.
  - **Migration.** Mail approval arrived after D11. On first start, every project whose outbound
    was approved (for its current owner) is granted mail approval, once (a marker in
    `mail_global`); a mere outbound request implies nothing, and a project that only received
    mail is refused from then on until approved. Prod had no mail domains and no
    outbound requests at the time (checked 2026-12-21), so it granted nothing there.
- **Outbound approval (D11, decided), on top of mail approval.** Outbound is off for every project, and every free account. Only an
  admin turns it on (`jkbase mail outbound approve <project>`, admin token). `jkbase mail outbound
  request` lets a tenant record what they'd use it for. At launch the only approved projects are
  Joe's and lost-conn's. This is also the gate the SES production-access review will ask about. Any
  loosening (paid plans, say) is a later product decision, not a default.
- **Caps (decided).** Per project: 200 messages per day after approval (raised by admin, like build
  minutes), messages per minute (burst 20), recipients per message (50). Transactional and marketing
  share the daily cap. A warm-up schedule doubles the daily cap weekly up to the admin-set ceiling,
  while bounce and complaint rates stay clean.
- **Reputation gate.** Rolling 7-day rates per project **per stream**, counted only once that stream
  has sent ≥ 100 messages: hard bounce > 3% **or** complaint > 0.08% → automatic **pause of that stream**, event to the owner,
  admin to unpause. That's deliberately inside SES's account-review thresholds (~5% / ~0.1%). SES
  Tenants' own auto-pause is the second line.
- **Kill switch.** `jkbase mail outbound pause <project> [--stream …]` (both streams by default), and
  a global pause for all outbound. An admin pauses the whole project for abuse; the automatic gate
  pauses only the stream whose rates crossed.
- **No content scanning in v1.** Senders are hand-approved and capped, so outbound content scanning
  isn't worth its false positives yet. Revisit if abuse gets past the approval step.

**As built in M2 (transactional stream only; where §4(d)–(f) left a choice, or the build found a
better one):**

- **The `DeliveryBackend` trait is split by process.** Provisioning (`MailProvider`,
  `jkbase-control/src/mail/provision.rs`; `SesProvisioner` in `jkbase-server/src/mail_ses/`) runs in
  the trusted server, which holds the DKIM keys and approval state. The sandboxed edge only
  `submit`s (`jkbase-mail/src/backend/`), so its credential can only send and it never sees a
  private key (P0-MAIL-8). Two IAM users: `jkbase-mail-send` (SendEmail, only with a `prj-*` tenant)
  and `jkbase-mail-control` (tenants, configuration sets, identities, pause; can't send).
- **Provider names use a random `mail_id`**, minted when outbound is requested: tenant and
  configuration set are both `prj-<mail_id>-tx`. Counters and suppressions are keyed by it, so a
  re-created slug (new owner, new `mail_id`) starts clean, and teardown works from the provisioned
  row even after the project row is gone.
- **Provisioning is a reconcile pass**, like DNS: for each approved project, the tenant +
  configuration set (account suppression off, events to our SNS topic), one BYODKIM identity per
  verified domain with MAIL FROM `bounce.<domain>` (the private key sent as base64 PKCS#1 DER),
  association, and the provider pause mirrored from ours. Each step is recorded as it succeeds, so a
  failed call resumes next pass; an identity a domain's new owner still uses is dissociated, not
  deleted. An identity is recorded (and so sendable) only once it is associated. A provider
  NotFound on a key switch or a pause (the identity or tenant gone at SES) drops what was recorded,
  so the next pass re-creates it rather than retry against nothing.
- **D11 gates DNS too:** records are published only for approved projects (outbound and mail
  approval both), and losing either unpublishes at once.
- **Rotation switches the provider first.** Once a pending key has been visible a negative-cache
  TTL, the provisioner switches the identity to it; the DNS reconciler promotes only when the
  provider already signs with the pending key.
- **The daily cap counts recipients**, not messages (stricter: a 50-recipient message is 50).
  Warm-up starts at 200/day and doubles per week since approval up to `mail_sent_per_day`; lifting a
  gate pause restarts warm-up. The 20/minute burst is per `mail_id` and in memory (a restart forgives
  at most a minute; the daily cap is durable). A project blocked for bandwidth can't send:
  `mail_bytes` count toward bandwidth (§4(i)). `mail_bytes` is the leg to the provider, which
  jkbase pays for wherever the message came from; a send from the project's own VM also crossed
  its TAP, and that leg is metered as the VM's traffic like any other request it makes.
- **The gate is one write transaction** (`Store::authorize_mail_send`): key → owner re-bind →
  approval → global/project/stream pause → stream → provisioned → From/Sender alignment → recipients
  → suppression → size → bandwidth block → daily cap → burst → reservation. A refusal reserves
  nothing. Failed and released sends return their reservation.
- **One canonical form per address** (`jkbase_common::mail_address::canonical_address`), re-derived
  by the server (never trusted from the edge) wherever an address is keyed or compared: send
  records, suppression and unsubscribe keys, provider-event matching, the inbound ledger and the
  RCPT duplicate check. Local part: a dot-atom, ASCII-lowercased; a quoted dot-atom is unquoted,
  any other quoted local part refused. Domain: lowercase IDNA A-labels, ≥ 2 labels, no trailing
  dot. Outbound also requires ASCII (no SMTPUTF8 local parts). The edge's parser admits only
  addresses that have one, and sends the quoted dot-atom unquoted.
- **One copy per recipient** (decided 2026-12-17). SES's complaint event lists *everyone* the
  message went to at the complainer's domain, not who complained, so one submission to several
  people meant one person's complaint suppressed, and counted against the gate, all of them. Now a
  message is spooled once and submitted separately to each recipient; every copy has the same
  bytes, so `To`/`Cc` still name everybody. The send record keeps a provider id per recipient
  (`sent`) or why theirs didn't go (`unsent`), an event counts only for the recipient its id was
  recorded for, and each copy is metered and refunded by itself. The send is `submitted` once every
  copy is settled and at least one went. SES bills and rate-limits by recipient either way. A
  message sends at most 10 copies, or for 10 s, before it goes back in the queue, so a long list
  doesn't hold up other mail. This is for the transactional stream (marketing already has one
  recipient per send); §12.2 has the mailbox question.
- **"Not spam" isn't a complaint.** SES delivers some feedback reports as complaints in which nobody
  complained: `complaintFeedbackType` `not-spam` (a recipient taking a message *out* of spam) and
  `auth-failure` (a receiver's authentication report). The edge drops both. Any other type, or no
  type, counts.
- **Pauses stop spooled mail too.** The edge asks `/v1/check` before every copy: a
  pause holds the message (it still expires at 24 h), a lost approval or project drops it.
- **A recipient suppressed while a message waits is dropped from it** (both streams; decided
  2026-12-17), and the others still get it. The server takes them off the send record at
  `/v1/check`, returns their share of the daily cap, and answers with the recipients left; the edge
  submits only to those of them it hasn't settled itself. Lifting the
  suppression doesn't put them back. If nobody is left the send ends (failed, if no copy had
  gone). They are listed as
  `suppressed` in the mail log, and the message's own `To`/`Cc` headers still name them.
- **A NotFound from SendEmail is temporary**: our configuration set or tenant mid re-create is a
  platform fault, not the sender's. A 4xx from our own server other than 400/409/413 (a 404 or
  405 from version skew) is retried, never a silent drop.
- **Delivery is at-least-once.** SES has no idempotency key: a crash after SES accepted but before
  the edge recorded the id, or an accept whose answer was lost, can send that one recipient a
  second copy (an ordinary stop finishes the copies in hand first). Nothing downstream can spot
  it: SES replaces the `Message-ID` and `Date` we stamp with its own on every submission. Once the
  id is recorded only the report is retried, and no other copy goes until it lands.
- **The spool** keeps envelopes in `RedbControlStore` and bodies as fsync'd files (temp, fsync,
  rename, fsync dir) before `202`; `LocalFsBlobStore` wasn't used because it doesn't fsync the
  directory after its rename. The per-project queued-bytes cap is reserved before any write.
- **A send is authenticated before any of its body is read.** After the head (5 s to arrive; one
  request per connection, 1024 connections) the edge asks the server `POST /v1/key` whose the
  bearer key is; an unknown key is a 401 with the body unread. What's left to a caller without a
  key, per source (the proxy-stamped address, IPv6 by /64): 32 requests in progress, and key
  lookups at 2 waiting or in flight and 5/s after a burst of 10. Lookups reach the server at most
  8 at a time platform-wide, handed out round-robin by source, so a flood from many addresses
  can't starve a tenant's; one that can't get a turn in 5 s is a 503. A known key is cached for
  60 s (8192 keys) only to skip the lookup; every send is still authorized in full.
- **Bytes are only held for a known key, charged to its project:** 48 MiB and 32 requests per
  project within 512 MiB, read as they arrive, and a body must stay ahead of a minimum rate (10 s
  grace, then 8 KiB/s; 120 s in all), so holding memory costs the holder bandwidth. Parse work
  (~3 more copies) has its own 256 MiB budget, taken once the whole body is in, of which a
  tenant holds at most 48 MiB (one largest body's parse), so its queue of maximal, deeply nested
  bodies waits on its own share and never delays another tenant's send. With hyper's
  per-connection buffers (1024 × 128 KiB) that's under 1 GiB; with the kernel's unread socket
  buffers, the SMTP sessions' own budget and the event poller's hand (1010 SNS envelopes, ~253
  MiB) it stays inside `MemoryMax=3G` (`api/mod.rs` has the sum).
- **SNS signing certs:** one becomes *trusted* only when a body for our topic verifies under it;
  trusted certs (4) are never evicted by fetched-but-unverified ones (a separate bounded cache)
  and are kept in the spool dir so a restart doesn't start cold. Fetches are single-flight per
  URL. The cert file name isn't narrowed to `SimpleNotificationService-<hex>.pem`; that bounds
  nothing and would refuse every real event if AWS changed the scheme.
- **The SNS topic must sign with `SignatureVersion=2`.** A new topic signs with 1 (SHA-1) by
  default; the edge refuses version-1 envelopes (`sns/tests.rs`), so every event would be lost
  until the topic is set to 2 (`aws sns set-topic-attributes --attribute-name SignatureVersion
  --attribute-value 2`). The live proof hit exactly this.
- **AWS resources (account 315720995216, `ca-central-1`; created 2026-12-15, Joe-approved).**
  - SNS topic `jkbase-mail-events`. Only `ses.amazonaws.com` may publish to it, and only with
    `aws:SourceAccount` set to our account. It signs with `SignatureVersion=2`.
  - SQS queue `jkbase-mail-events`. SSE-SQS, **14-day retention** (`MessageRetentionPeriod`
    `1209600`, SQS's longest), 60 s visibility, 20 s long-poll. It was created with 4 days; raising
    it is an M6 step. What a whole outage of our side leaves unreceived waits here, so the
    retention is the longest server outage that loses no unreceived event (what was received
    reaches the dead-letter queue after ~55 h and must be redriven within 14 days of its first
    enqueue, which the DLQ-depth alarm is for); an alarm on the queue's
    `ApproximateAgeOfOldestMessage` (say past 1 day) pages well before it. The edge's freshness
    window and the server's replay memory are sized from it (`sns::EVENTS_QUEUE_RETENTION_SECS`).
    Its policy allows only `sqs:SendMessage` from `sns.amazonaws.com` with `aws:SourceArn` equal
    to the topic. It is subscribed to the topic with raw delivery off, so the SNS envelope and
    its signature survive.
  - Dead-letter queue `jkbase-mail-events-dlq`. 14-day retention; the redrive moves a message
    there after 5 receives (`maxReceiveCount`), and only from the events queue. Its policy only
    denies other accounts and grants nothing. A message in it is an event we could not apply:
    the operator reads the edge's `error!` line for its SNS MessageId, fixes the cause and
    redrives.
  - IAM user `jkbase-mail-send` (the edge) has one inline policy with two statements:
    - `ses:SendEmail` and `ses:SendRawEmail` on `identity/*` and `configuration-set/prj-*`,
      with `ses:TenantName` like `prj-*`;
    - `sqs:ReceiveMessage`, `sqs:DeleteMessage` and `sqs:ChangeMessageVisibility` on
      `arn:aws:sqs:ca-central-1:315720995216:jkbase-mail-events`, and nothing else.
  - IAM user `jkbase-mail-control` (the server's provisioner) is unchanged from M1/M2.
  - Keys are in 0600 files outside the repo, and Pimble Personal/Keys records where they are.
- **One non-event message is acknowledged:** SES's verbatim topic-setup notice ("Successfully
  validated SNS topic for Amazon SES event publishing."), sent when a configuration set gains its
  SNS destination. It arrives whenever SES gets to it, interleaved with real events. Only that
  exact text is deleted as done; any other verified notification that isn't a readable event is
  logged as an error and left for the dead-letter queue, so an SES format change surfaces instead
  of silently dropping events.
- **Our own outage doesn't spend receives.** The 5 receives before the dead-letter queue are the
  scarce thing, so an event that fails for our reasons (server down or hung, 5xx, cert fetch) is
  *held*: kept hidden (300 s, renewed in batches every 90 s at the latest, before every chunk,
  receive and pause, so it never reappears while held), retried every round, and handled at most
  25 s at a time. Each receive is held up to 11 h (SQS's limit is 12 h), so 5 receives ride out
  ~55 h before the dead-letter queue.
- **No project holds up another's.** The poller's hand (1000) is shared by project, keyed by
  SES's own `ses:tenant` tag (the configuration set if absent), which tenants can't set and which
  is used for fairness only, never attribution. Retrying the held goes round-robin by project, ten
  at a time, stopping at the first all-failed chunk or after 60 s. Past 1000 in hand, the project
  with the most in hand *parks* its most-failed events: their visibility is set to the rest of
  their hold and they leave the hand, with a warning. Parking costs no receive a hold wouldn't
  (one per 11 h); a parked event just isn't retried until it comes back. So one project whose
  events always fail (a per-project 5xx) rides its own receives into the
  dead-letter queue while everyone else's are still received and applied a round or two after
  they arrive.
- **A whole outage holds everything.** The receive stops at a full hand only when our side looks
  down for everyone: since the server last answered any event, events of two or more projects
  failed and the server doesn't answer a health check (`/v1/health`, an empty write transaction,
  asked only then), or an envelope couldn't be verified. Several projects failing while the server
  answers is those projects' failure: their excess is parked like one project's. When it is down,
  nothing is parked; the rest waits in the
  queue, spending nothing, and rounds back off to one a minute until the server answers a retry.
  One project's failures alone never stop the receive. Residual: a whole outage while only one
  project's events arrive looks like that project failing, so its events past 1000 are parked and
  come back when their hold ends rather than when the server does.
- **An event that matches no send yet** (it beat the edge's `submitted`) is held too and asked
  about again after 30 s, then 2 min, and dropped with a warning on the server's third such
  answer. The grace counts answers, not receives, so receives spent by restarts never cut it short
  (a restart, or parking, starts the count again).
- **Freshness is 28 days**: the dead-letter queue's 14 plus the events queue's 14 after a redrive
  back to it, so a late redrive is still applied. The server remembers applied SNS ids for 29
  days, so a replay inside the window is still a duplicate.
- **A failing event backs off on its own** (doubling from 1 s to 60 s per message), so a server
  that answers its health check but fails some events isn't asked about them every round, while
  the rest of the queue is received as before.
- **A refusal of jkbase's own request** (stale key, clock skew, IAM) keeps the mail until the 24 h
  horizon; only a message-specific SES error fails it at once.
- **Spooled mail is re-checked against its sender before every attempt:** a From domain the
  project no longer holds, or a revoked key, drops it.
- **The edge's unit** hides `/var/jkbase` (the store, holding every DKIM key, and the server's
  tokens) and the private address ranges (the tenant bridges) from the edge entirely.
- **The edge socket** (`/run/jkbase/mail-edge/policy.sock`) lives in a root-owned 0711 directory;
  the socket is 0660 and the server checks `SO_PEERCRED` (the edge's uid, never root) on every
  connection. Replies: 200 done, 409 final (stop retrying), 5xx retry.
- **Not in M2:** the `[mail.events]` webhook (M4 brings `[mail.*]` config), marketing (M2b),
  VM submission (M3), and the console tab (M5). In capture mode nothing is DKIM-signed (SES signs
  in production).

### 4(g) Inbound dispatch to the app

```toml
[mail.inbound]
route = "/_jkbase/mail"          # path on this project's app the host POSTs to
recipients = ["support", "hello", "reply+*"]   # local parts accepted; "*" = catch-all

[mail.events]
route = "/_jkbase/mail-events"   # delivered / bounced / complained / failed for outbound
```

`[mail]` is a new optional section on `ProjectConfig` (`crates/jkbase-common/src/config/mod.rs`).
It has no effect until the project is mail-approved (§4(f)): the RCPT gate answers for an
unapproved project's domains as for a domain we don't host.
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
- **No DNSBL (D14, decided).** Spamhaus's free terms exclude commercial use, and a paid feed isn't
  wanted now.
- Content scoring: later, open source (rspamd with its Bayesian classifier, sandboxed), §10. For
  mailboxes, Stalwart's own filter runs per project (§12).

**As built in M4 (§4(a), (b), (g), (h); where they left a choice, or the build found a reason to
differ):**

- **Where the code is.** In `jkbase-mail`: `src/smtp/` is the protocol core (`framing.rs` the strict
  line and DATA reader, `session.rs` the state machine, `server.rs` the accept loop and drain,
  `tls.rs` STARTTLS), generic over a `Handler` trait (`rcpt`, `max_size`, `data`, optional
  `connect` and `mail_from`), so M3's submission listener is a second `Handler` on the same core
  (which M3 extended: §4(d) "As built in M3").
  `src/inbound/` is the MX's handler, its spool, the dispatcher and the edge-protocol client;
  `src/activation.rs` is the edge's own fd adoption (§4(a)); `src/spool_budget.rs` the host-wide
  ceiling both spools share. Server side: the ledger and signing secret in
  `jkbase-control` (`store/mail_inbound.rs`, `mail/inbound.rs`), the recipient decision and the
  daily cap (`store/mail_inbound_gate.rs`), the app POST and the `mx.` cert in
  `jkbase-server` (`mail_inbound_host.rs`, `boot/mail.rs`), the wire types and HMAC in
  `jkbase-common::mail_inbound`.
- **The decision stays on the server.** The edge asks over the mail-edge socket: `rcpt` (accept
  with the project and its limits, `550` reject, `452` defer), `reserve` (end of DATA, before the
  spool and `250`), `release`, `accepted` (after `250`: the ledger rows and metering, idempotent),
  `deliver` (the server checks the body's hash,
  signs from its own ledger row, never from what the edge claims, and POSTs), `failed`, and
  `mx-tls`. A lost socket at RCPT is `451`, never an accept.
- **The daily cap is counted before `250`.** RCPT only reads the count. `reserve` decides every
  recipient again (binding, live rules, bandwidth block) and counts it, all or none, in one write
  transaction, keyed per `(in_id, project, recipient)`: parallel sessions serialize there, so none
  is answered `250` past the cap (`452 4.2.2`; one taken at RCPT and not now is `452 4.3.0`; a lost
  answer `451`, after a best-effort `release`). A spool failure releases. The report consumes
  reserved places; a recipient it names without one (an edge that skipped `reserve`) is decided in
  full and needs room, else the report is refused whole (`409`): a report can't count, meter or log
  mail the server wouldn't take. The ledger's `envelope_from` (null, or ≤ 256 bytes with an `@`, no
  control characters or angle brackets) and `remote_ip` (an IP, stored canonical) are checked, not
  trusted. A reservation never consumed nor released (the edge died between) is dropped after
  4 days with its place still counted: it only lowers that day's cap. **Residual:** a compromised
  edge can still fill a project's cap with mail the project would take, and the size it reports is
  its own (bounded by the cap times 25 MiB); it runs the MX, so it could refuse that mail anyway.
- **Deploy order: the edge and the server together, from one commit.** A server from this change
  facing an edge from before it loses mail: that edge doesn't call `reserve`, so its report needs
  room the server decides afresh, and a `409` there comes after the edge's `250` (accepted, then
  dropped); and it names submission peers by address, which the server no longer reads, so no
  keyless submission gets through. The other way round fails
  only temporarily: a new edge facing an old server gets no `reserve` route (`451`, the sender
  retries) and no `<policy socket>.attest` socket (`421`). So ship jkbase-server and jkbase-mail in
  one restart; if they must be staggered, the edge goes first, never the server ahead of an old
  edge.
- **Framing.** Lines are ≤ 1000 octets with CRLF, in commands and DATA alike. A bare CR or LF is
  `554 5.6.0`, an overlong line `500 5.5.2`, and both close the session: a sender that frames
  differently from us is exactly the smuggling case, so there's no "repair". DATA is dot-unstuffed
  as it streams and cut off past the limit with `552`, whatever `SIZE` claimed. Closing after a
  final reply lingers (FIN, then up to 2 s / 1 MiB of input discarded): closing with unread input
  sends RST, which can destroy the `552` and make the sender retry for days.
- **Limits** (`SmtpConfig`, `jkbase-mail` flags): 100 recipients (`452 4.5.3` past it), 50 messages
  and 1000 commands per session, 10 rejected commands, 5 min per command, 3 min per DATA read and
  10 min per DATA, 30 min per session, 30 s for the TLS handshake. 500 sessions, 10 per address
  (IPv6 by /64), 384 MiB of message data in memory in all and an eighth of it per address; a
  session reserves twice what it reads, for the rewritten copy. Header block ≤ 256 KiB and ≤ 1000
  fields, else `552 5.3.4`. Both spools together ≤ 4 GiB (`--spool-max-mib`): at the ceiling RCPT
  gets `452 4.3.1` and a send `503`.
- **Commands.** `PIPELINING`, `SIZE`, `8BITMIME`, `SMTPUTF8`, `ENHANCEDSTATUSCODES`, and
  `STARTTLS` while a certificate is installed. `VRFY` is `252`; `EXPN`, `AUTH`, `HELP`, `ETRN` are
  `502`; `BDAT` is `502` and closes (its chunk follows the command and would be read as commands);
  `BODY=BINARYMIME` is `555`. A non-ASCII address without `SMTPUTF8` is `553 5.6.7`. Bytes
  pipelined after `STARTTLS` close the session (they came in the clear), and TLS forgets the HELO
  and any transaction.
- **The `mx.` certificate.** Not the platform wildcard: the server issues `mx.{domain}` by DNS-01
  on its own and hands that one chain and key to the edge (`mx-tls`, refreshed hourly), so a
  compromised edge can't impersonate any other `*.{domain}` name. Until it exists STARTTLS isn't
  offered. A failed order backs off (5 min doubling to 24 h, the tenant-wildcard book; the `*.db`
  wildcard likewise), staying under Let's Encrypt's 5 failed validations per hostname per hour.
- **Spool.** `{spool-dir}/inbound`: one body per message and an envelope row listing a copy per
  recipient, written body → fsync → rename → directory fsync → envelope commit → `250`. The host
  ceiling counts a body once; each project's `mail_queued_bytes` counts it in full while that
  project has a copy waiting. A body without an envelope at start was never answered `250` and is
  deleted.
- **Dispatch.** A message is reported before any copy goes out; `409` there (a domain changed hands
  since it was reserved) drops it; any other refusal leaves it to be reported again. Copies go eight at a
  time across all messages, at most two for one tenant, a free slot going to the tenant that has held
  slots least (the seconds its tries held them, any outcome, halving every 5 min, plus what it
  holds now; then its least recently served project, then the earliest-due copy), so tenants
  whose apps answer slowly but fine can't take the releases a quick one needs; a tenant
  whose try held its slot and came to nothing (any of its projects) rests as long as the try took, so an app that hangs
  gets its slots at most half the time and can't delay other tenants' mail. A fast "server
  unavailable" closes a gate (5 s doubling to 60 s, then one probe at a time) instead of
  retrying at once. Each copy is retried apart on 1 min doubling to 1 h, until 3 days after receipt, then reported
  failed and dropped. A message whose body is gone is dropped. A server that can't be reached counts no
  attempt. Nothing is ever bounced.
- **Differs from §4(g): the server POSTs to the app VM itself, not through `jkbase-proxy`.** It
  wakes the VM through the same seam HTTP routing uses and POSTs to the agent on `:80` with an
  explicit `Host` (the VM's address), the way a cron fires a function. The proxy would add nothing
  here (no TLS, no tenant routing to do) and would put a public-facing hop in an internal path.
- **The rules come from the deployed tree.** The build writes `[mail.inbound]` as `_mail.json`
  beside the live tree (host-authored, re-validated on read), so a rollback rolls the rules back
  with the code, and RCPT reads them on every call. RCPT and delivery read the host's committed
  copy (`hosting/{p}/_mail.committed.json`, written at the deploy's commit point, past its last
  refusal, fsynced, a failed copy refusing the deploy; boot re-copies every project's from
  `live`), never `live` itself: `live` swaps before a deploy
  commits, so a refused deploy's rule would accept mail that delivery then dropped. A deploy injects `JKBASE_MAIL_SIGNING_SECRET`
  only when the tree takes mail; the server refuses to sign before the secret exists. The MX
  record is in the tenant record list (above). `[mail.events]` is parsed and refused at deploy
  until it's delivered.
- **Authentication.** `mail-auth` **0.13**, not the current 0.17: 0.14 and later need mail-parser
  1.x, which needs rustc 1.98, and the workspace pins 1.95. `Authentication-Results` is ours,
  folded, with control characters replaced; `Jkbase-Mail-Auth` is its one-line form. A message
  needs exactly one `From` field naming one domain (`550` otherwise): DMARC exempts any other
  shape, which would let `From: ceo@bank` ride beside a second author past the bank's
  `p=reject`. DMARC rejects on a definite `p=reject` fail, unless the newest ARC seal validates
  and its `d=` is one of `--arc-trusted-sealer`. The whole check is bounded at 30 s, and at most
  8 DKIM signatures and 10 ARC sets are verified; a check that can't finish (the bound, or the
  DMARC record's lookup failing) is `451`, so slowing the lookups down never turns a reject
  into an accept.
- **The app's headers are printable ASCII.** Addresses and auth results outside it (SMTPUTF8
  mail) are percent-encoded (`header_value`; `%` itself too), and the signature covers the values
  as sent: raw UTF-8 in an HTTP header reads differently in every stack, so an app's check would
  fail and the copy be lost. The app decodes after verifying.
- **Bounded on the server.** A deliver takes its slot (8 at once) before its body is read, and
  the mail-edge socket serves at most 64 connections, so the edge can't make jkbase-server hold
  more than a few messages in memory.
- **Drain.** On stop the edge closes its copy of the listener (systemd keeps `:25` and its
  backlog), tells idle sessions `421 4.3.2` at once, lets a session inside DATA finish for
  `--smtp-drain-grace-secs` (20 s) and then `421`s it too; the unit's stop timeout is 40 s.
- **jkbase's own addresses** (`src/inbound/platform.rs`; the mailto unsubscribe of §4(l)). The
  server classifies `unsub.<suffix>` recipients at RCPT, since only it knows the suffix, and
  answers a `platform` variant carrying the token it verified, so the edge routes on nothing it
  parsed. `u-{token}@` is taken only for a token whose row exists and whose MAC verifies; a
  made-up one is `550 5.1.1` after one read transaction, as is any other local part there;
  `confirm@` (auto-replies to confirmations) is taken and discarded unread. Such a transaction
  never holds a tenant's recipient: whichever kind comes second gets `452 4.5.3`, so the sender
  sends it apart. It is capped at 64 KiB, skips SPF/DKIM/DMARC, the spool ceilings, the spool,
  metering and the ledger, and before the `250` records each distinct token once
  (idempotently) on the server; a server error or a lost socket is `451`, so a well-formed
  unsubscribe is retried, never bounced. A hostile sender gets nothing new from it: the MX's
  per-address session, recipient and rejected-command limits apply, and a token it holds can do
  no more than the one-click POST already can.
- **Not done in M4:** the edge's resolver (the host's is jkbase-server's forwarder on
  `172.16.0.1`, which the edge's `IPAddressDeny` blocks; choosing one is M6), the socket unit's
  install and `:25` in the firewalls (M6), a tenant-facing inbound log (`jkbase mail log` covers
  outbound), and signing-secret rotation.

### 4(i) Metering & quota

New hourly-bucket usage fields with `QuotaLimits` entries (`jkbase-control/src/store/quota.rs:47`)
and admin `jkbase quota --set-…` flags (`jkbase-cli/src/commands/quota.rs`):

| Resource | Default | Notes |
|---|---|---|
| `mail_sent` (messages) | 0 until approved, then 200/day → warm-up | the outbound cap |
| `mail_received` (messages) | 2,000/day | |
| `mail_queued_bytes` (inbound + outbound spool) | 256 MiB per project, plus the host-wide ceiling (§4(b)) | full → `452` |
| `mail_bytes` (in + out) | counted into the existing bandwidth quota | no new billing line |

Re-subscribe confirmations (§4(l)) are counted in none of these; they are metered to jkbase (§4(e)).

### 4(j) Logging & retention

Delivery logs hold **envelope metadata only**: ids, envelope from and to, size, status, provider id,
timestamps. No subjects and no bodies. Kept 30 days. Re-subscribe confirmations go to a
jkbase-only log, never the project's (§4(e)). Message bodies are deleted from the spool
after delivery (inbound) or after the provider accepts them (outbound). No BAA is planned, so the
ToS excludes PHI (D15); this retention rule is about minimising what jkbase holds, not compliance.

### 4(k) Tenant surface

- CLI: `jkbase mail approval request|status`, `jkbase mail domain add|list|verify|rotate|remove`,
  `jkbase mail key create|list|revoke`, `jkbase mail outbound request|status`, `jkbase mail log
  [--failed]`, `jkbase mail suppression list|remove`. Admin: `jkbase mail approval
  queue|approve|revoke`, `jkbase mail outbound approve|pause|unpause`, `jkbase mail suppression
  lift`, quota flags.
- **Lifting a suppression** (decided 2026-12-17): an owner may lift a hard bounce (a typo or a full
  mailbox gets fixed), never a complaint, which is the recipient saying no. A platform admin may
  lift either. A complaint about an address already suppressed for a bounce takes the row over, so
  the owner can't lift it as a bounce. Suppressions are per project: the complaint was about that
  project's mail, and another project sends only with its own approval.
- Console: a Mail tab (domains with DNS-record status, keys, recent log, suppression list).
- SDK: `sdk/js` grows `sendMail()` and `verifyInboundSignature()`, zero dependencies like the rest.
- Docs page with the DNS records and a full worked example.

### 4(l) Marketing mail: newsletters to opted-in lists

Allowed in Phase 1 alongside transactional; **bulk mail (recipients who never opted in to this
sender) never is** (§2.3). Gmail and Yahoo's 2024 sender rules make the marketing requirements
concrete, and they are enforced at the gate, not left to the tenant:

- **Two streams per project.** Every message is `transactional` (default) or `marketing`, set by the
  API's `stream` field or the `Jkbase-Mail-Stream` header on SMTP submission (stripped before
  delivery). Each stream is **its own SES tenant** with its own configuration set (§4(e)), and
  jkbase's reputation gate is per stream (§4(f)), so a newsletter's complaints pause marketing
  without stopping password resets, at jkbase and at SES. Both streams share the project's daily cap.
  Sending a newsletter as `transactional` to dodge the unsubscribe is a ToS breach. The gate flags
  it: the same body hash to more than 50 recipients in a day on the transactional stream raises an
  admin event.
- **One-click unsubscribe (RFC 8058), injected by jkbase.** On every `marketing` message jkbase adds
  `List-Unsubscribe: <https://mail.{domain}/u/{token}>, <mailto:u-{token}@unsub.m.{domain}>` and
  `List-Unsubscribe-Post: List-Unsubscribe=One-Click`, replacing any the tenant set.
  - **Token:** a random 128-bit id for a stored row (project, list, recipient), plus a 64-bit MAC over
    the id under a per-project key, encoded lowercase base32 (192 bits, 39 characters unpadded, so it fits a mailto
    local part). It reveals nothing and can't be forged or enumerated. The row is created at send.
  - **HTTPS:** a POST records the unsubscribe within the request. A GET only shows a page with two
    buttons, "unsubscribe from *list*" and "unsubscribe from all of *sender*'s marketing". Link
    scanners prefetch GETs, so a GET never changes anything.
  - **mailto:** `unsub.m.{domain}` has an MX pointing at jkbase's own MX (`mx.{domain}`), a static
    record the reconciler owns. jkbase-mail accepts mail there only for well-formed tokens that
    verify, and only to record the unsubscribe; it never replies or bounces (P0-MAIL-3). `unsub` sits
    under the reserved `m` label, so no tenant can claim it.
  - Either path sends an `unsubscribed` event to the project's `[mail.events]` route.
  - **DKIM coverage:** Gmail honours one-click only if the DKIM signature covers both headers. S1
    checks that SES's BYODKIM signature includes `List-Unsubscribe` and `List-Unsubscribe-Post`.
- **Per-project unsubscribe list, enforced.** A `marketing` send to an address that unsubscribed from
  that list, or from all of the project's marketing, is dropped at the gate with an event, as a
  suppression is. Addresses match in canonical form (§4(d) "As built in M2"). **The tenant can't undo it, start a re-subscribe, or
  see anything that completes one.** There is no tenant `resubscribe` call. Assume every
  unsubscribe token can leak to the tenant (ARF complaints and some auto-replies carry full
  headers), so a token can unsubscribe but never re-subscribe. Two ways back, both run by jkbase:
  - **Undo, for a misclick.** A POST that newly unsubscribes returns a page with an Undo button
    whose nonce exists only in that HTTP response: single use, 10 minutes, and it reverts only the
    record that POST created. A POST on an already-unsubscribed scope creates nothing and offers no
    Undo, but any later unsubscribe request (POST or mailto) of that (project, address), including
    one that changes nothing, voids every outstanding nonce. So a tenant replaying a leaked token can at most undo its own unsubscribe,
    and can't beat the recipient's click and then revert it. No mail is involved.
  - **Re-subscribe, started by the recipient on jkbase.** `https://mail.{domain}/r/{project-id}` is
    a jkbase page the tenant may link to (from its signup form, say). The recipient enters the
    address (POST; never in a URL) and solves the form's challenge (below). jkbase answers the same
    page in the same time either way: the request is only queued, and a worker decides later. It
    sends a confirmation only if that address has an unsubscribe in that project, isn't suppressed,
    and has had none from this project in the last 30 days; an eligible request then waits its turn
    in the project's queue (below), and a request inside the address's 30-day window waits until the
    window ends rather than being dropped. Only a confirmation actually sent uses up the address's 30-day
    allowance. The limit is keyed on (project, case-folded address),
    not on list, so list names don't widen it, and a new project has no unsubscribes to mail
    about. The confirmation goes from jkbase's own address (`confirm@unsub.m.{domain}`, jkbase's
    envelope sender, no Reply-To; sent on the project's own marketing SES tenant, below), so auto-replies, out-of-office
    quotes and bounces come back to jkbase, which discards them. Its text is fixed by jkbase and
    names only the verified From domain, so it can't carry tenant content. Its link holds a fresh
    128-bit token (stored hashed, single use, 7 days). Opening it shows the address's unsubscribed
    scopes in that project (each list, and "all"; under "all", also each list the project has sent
    on in the last 90 days, so the recipient can pick exceptions); only a POST of the boxes the
    recipient ticks lifts them, and the tenant gets a `resubscribed` event naming the scopes. A
    complaint about a confirmation stops confirmations to that address from every project for 180
    days (below).
  - **Caps on confirmations (D16).** The form can be scripted from both sides. A hostile tenant
    knows every address that unsubscribed from it (its `unsubscribed` events) and can submit them
    all. An outsider can subscribe mailboxes of their own (a catch-all domain gives unlimited
    addresses) to any public newsletter, unsubscribe, ask for confirmations and report them. So each
    confirmation's cost falls on the project it's for, and there is no shared switch to pull:
    - **Sent on the project's own reputation.** A confirmation goes out through the project's
      marketing SES tenant and configuration set (`prj-…-mk`; jkbase's `unsub.m.{domain}` identity is
      associated with every marketing tenant, §4(e)), and its bounces and complaints count in that
      project's marketing gate (§4(f)) like a newsletter's. There is no shared confirmation tenant,
      no global breaker and no global bucket. Its SES events are attributed by stored message id as
      usual but never forwarded to the tenant's `[mail.events]` route, so the tenant can't see who
      asked. Confirmations are made by `jkbase-mail` itself, not submitted by the tenant, so the
      policy above (§4(d)) doesn't apply to them, and they don't count toward the project's daily
      send cap: otherwise outsiders' requests would eat the tenant's own quota. They count only
      toward this subsection's cap and the marketing reputation gate.
    - **Only addresses the project has mailed.** An unsubscribe exists only through a token from a
      marketing message the project sent to that address. So every eligible address cost a real send
      from that project, and gets at most one confirmation per 30 days.
    - **Per-project cap, set only by the project's own sending:** at most max(20, 1% of the distinct
      addresses its marketing stream reached in the last 30 days) confirmations in any 24 hours.
      Complaints don't shrink it, and nothing an outsider sends to jkbase moves it. A new project
      gets 20.
    - **Queued, never silently dropped.** Eligible requests wait in a per-project FIFO, one entry per
      address (a repeat keeps its place), served at the cap; eligibility is checked again when an
      entry is served. The page never shows the queue: it always says the same fixed text (a
      confirmation, if one is due, arrives within 7 days, or it may take longer). A live wait would
      be an oracle: the tenant could submit a known unsubscriber and see whether the queue grew (so
      whether that address had already asked), or watch it grow to time real requests. A queue more
      than 7 days behind shows in the admin digest. While the project's marketing stream is paused,
      its queue waits.
    - **Challenge on the form:** a proof-of-work puzzle issued by jkbase (about a second of browser
      work, bound to the request and single use; no third-party CAPTCHA). A source (IPv4 /32, IPv6
      /64) that asks often gets a harder puzzle, not a refusal, so users sharing a CGNAT address pay
      seconds, not a lockout. This raises the cost of scripting; the points above bound the harm.
    - **Complaints and bounces.** A complaint about a confirmation stops confirmations to that
      address from every project for 180 days (it only ever affects the address that complained,
      and it expires, so a recipient annoyed by an outsider's requests isn't locked out for good); a
      hard bounce stops confirmations to it. Neither reaches the project's suppression list or
      events (§4(e)). One daily admin digest, not an event per
      complaint, lists projects whose confirmations drew complaints or whose queue is over 7 days
      behind, so an admin can look at the tenant behind either.
    - **Why no one can stop re-subscribe for other projects.** No rate is computed over jkbase's
      confirmations as a whole, so there's no small window or "distinct projects" count to tip. A
      complaint or bounce lands only on its own project's gate and its own address.
    - **Why an outsider can't deny it on a victim.** The only switch is the victim's own marketing
      pause, which needs complaints over 0.08% of the victim's whole marketing volume. Each
      confirmation goes to an address the victim already mailed, which could as well have reported
      that newsletter, so confirmations at most double what any subscriber can already do, and the
      pause stops the newsletter, not re-subscribe in particular. The cap can't be shrunk from
      outside. Keeping it full needs at least 600 addresses, or 3/7 of the project's real audience
      if more (each refills once per 30 days, and each grows the cap it fills), all mailed by the
      project and all unsubscribed, which the tenant sees. Even then real requests keep their place
      in the queue: delayed by about (fake addresses ÷ cap) days, never dropped. Likewise a tenant
      that submits all its unsubscribers up front uses up their 30-day windows; a real request in
      that window waits for it to end (at most 30 days), and every one of those unwanted
      confirmations counts in the tenant's own gate.
    - **Why a hostile tenant can't spend jkbase's reputation.** Its confirmations go out on its own
      SES tenant and count in its own gate: if they draw complaints, the gate pauses its marketing
      stream, confirmations included, with no admin step, and SES's own per-tenant policy can pause
      only `prj-…-mk`. Each address gets at most one per 30 days and none after a complaint, and the
      daily count is at most 1% of the audience the project already mails.
    - **Residual.** Mailbox providers keep their own reputation for the From domain
      `unsub.m.{domain}`, which every project's confirmations share; and a tenant with a large,
      clean newsletter can spend some of its own margin under 0.08% on unwanted confirmations. Gmail
      sends no per-message complaint reports to SES, so Gmail users' reports on confirmations never
      reach any project's gate and fall only on `unsub.m.{domain}`'s reputation. The per-address
      limit and the cap bound this, but a project with a large audience and a raised cap could still
      spend it, so jkbase watches that domain in Gmail Postmaster Tools and the daily digest flags
      projects with high confirmation volume. S1 proved one identity in two tenants; M2b confirms
      jkbase's identity can join a realistic number of marketing tenants (thousands).
    - **Accepted leak (Joe, 2026-12-14).** The marketing gate counts confirmations, and the tenant
      sees whether the gate paused it. A tenant can steer its own bounce rate to sit exactly at the
      gate's line (mail dead addresses on a domain it controls), then submit a known unsubscriber on
      the form: if the gate trips, a confirmation went out, so that address had *not* asked in the
      last 30 days; if not, it had. Each probe answers one yes/no about an address the tenant already
      knows unsubscribed, and pauses the tenant's own marketing. Closing it would mean judging
      confirmations by a separate pause, which an outsider with a few addresses could then hold
      shut on any project, 7 days at a time; the denial is worse than this leak.
  - **After "unsubscribe from all".** "All" also blocks lists that don't exist yet. Re-subscribing
    to list `L` adds an exception to it, not a deletion: the gate drops a send to `L` unless the
    newest record for `L` is a re-subscribe newer than the newest "all". A later "unsubscribe from
    all" therefore overrides every earlier exception, and a later unsubscribe from `L` removes
    `L`'s. Lifting "all" itself is a box of its own and leaves per-list unsubscribes in place.
  - **Support.** No admin or support path lifts an unsubscribe directly, since that would just
    move the tenant's request to us. Support can point a recipient at the page above; an erasure
    request turns the stored address into a keyed hash, so the block survives it.
  - **The bound.** The only mail a tenant can cause to an unsubscribed address is a jkbase-worded
    confirmation, by submitting the form itself: at most one per (project, address) per 30 days and
    none after the address complains about one, at most max(20, 1% of its 30-day marketing audience)
    a day, sent on the project's own SES tenant and counted in its own gate.
    Zero would need address proof without mail; mail *from* the address isn't proof, because a
    tenant can aim the recipient's auto-responder at any jkbase address.
- **`list` id required** on marketing sends (a short tenant-chosen name, such as `weekly`; it must
  match `[a-z0-9-]{1,32}`, since jkbase shows it on its own pages), so
  unsubscribes are per list, and the log can say which list a complaint came from.
- **Complaint threshold stays 0.08%,** measured per stream (§4(f)). Gmail's line is 0.3%, and SES reviews
  near 0.1%, so pausing at 0.08% keeps the shared account well clear.
- **What jkbase doesn't do:** list storage, double opt-in flows, templates, scheduling, campaign
  analytics. The tenant's app owns its subscribers; jkbase owns the compliance gate. A hosted list
  manager could come later.
- **ToS.** The tenant must have the recipient's opt-in to that sender, a physical address in the
  footer (CAN-SPAM) is the tenant's responsibility, and purchased or scraped lists end the project's
  outbound.

**As built in M2b (where this section left a choice, or the build or its adversarial review found
a gap):**

- **Two tenants per project.** `prj-<mail_id>-tx` and `prj-<mail_id>-mk`, each with a
  configuration set of the same name. Every identity of the project is associated with both, and a
  stream counts as provisioned only once all of them are. An M2 row (transactional only) gains its
  marketing tenant on the next pass, and a failing association holds back only that stream, never
  the row's pauses or key switches. One identity can join thousands of tenants: SES has no
  per-resource association quota (a live probe associated one identity with 147 tenants). The real
  ceiling is 2 tenants and 2 configuration sets per project, about 5,000 projects at default quotas.
  CreateTenant throttles at roughly 15 to 20 concurrent calls; the provisioner retries on its next
  pass.
- **jkbase's confirm identity** is `unsub.<suffix>`. Its DKIM key is kept in the store's global
  table and generated on first use, with or without a DNS provider. Its records are
  `jk1._domainkey.unsub.<suffix>` and `bounce.unsub.<suffix>` (MX plus SPF), so its MAIL FROM is
  `bounce.unsub.<suffix>`. It is associated only with `-mk` tenants and is never deleted by a
  project's teardown. Mail domains under the mail suffix are refused, so no project can claim it.
- **Unsubscribe headers.** `List-Unsubscribe: <https://mail.{domain}/u/{token}>` and
  `List-Unsubscribe-Post: List-Unsubscribe=One-Click`. The tenant's own copies are removed and the
  body is never touched. The token is base32(16-byte id ‖ first 8 bytes of an HMAC), 39
  characters, and made-up tokens are rejected on a read transaction. The `/u` and `/c` pages'
  GETs read on a read transaction even for a valid token; only a real change takes the writer. **The mailto address
  `u-{token}@unsub.<suffix>` and its MX are added only with `--mail-inbound-mx`**, that is once
  M4's listener receives them. An address nobody reads would lose the unsubscribes of every client
  that uses it. The MX receives it as one of jkbase's own addresses (§4(h) "As built in M4"): the
  message records the token's list unsubscribe (`/v1/unsub/mailto`, no Undo, as RFC 8058 needs
  none) before the `250`.
- **Gate and spool.** A marketing send names a `list`, has exactly one recipient, and is refused
  as `unsubscribed` when the recipient's newest record for that list (or a newer "all") is an
  unsubscribe. The worker's pre-submit check asks again, so mail already waiting in the spool is
  dropped once its recipient leaves or is suppressed.
- **Scopes.** One record per address per scope (`all`, `list:<name>`). A new "unsubscribe from
  all" counts as already done only if no list exception is newer than the last one, so it always
  ends older exceptions. Undo works for 10 minutes, needs the page's nonce, and a replayed token
  can't use it.
- **Re-subscribe.**
  - The proof of work asks for 19 bits (up to 23 for a busy source). It is single use and expires
    after 600 s.
  - Spent nonces are kept by expiry minute; when the set is full, the oldest are forgotten rather
    than new answers refused. A replay buys nothing, because the server keeps one pending request
    per address.
  - The queue is ordered by when each request comes due, which is max(now, the address's last
    confirmation + 30 days). Waiting entries therefore never hold back due ones.
  - Up to max(20, 1% of 30-day reach) confirmations a day are leased to the edge for 900 s. The
    edge never submits within 120 s of a lease's end.
  - An expired lease is voided, its link removed, before the entry is leased again.
  - A lease is shared across projects: least recently leased first, each up to an even share,
    then the remainder, so one project's backlog can't starve another's confirmations.
  - A bounce on a confirmation blocks the address from confirmations for good; a complaint blocks
    it for 180 days. The block is platform-wide, so a tenant probing the gate can also learn that
    an address complained about another project's confirmation, a leak of the same size as the
    accepted one above. Joe accepted it on 2026-12-15 (D16).
- **Events outbox.** `GET /projects/{id}/mail/events?after=` lists deliveries, hard bounces and
  complaints per stream, plus the unsubscribe lifecycle, with nothing about confirmations. It keeps
  30 days and at most 10,000 events. Its cursor is a counter the retention sweep never deletes.
- **Bulk on transactional.** The same body hash to more than 50 recipients in a day flags the
  project in the admin digest.
- **Recipient pages** (`/u`, `/u/…/undo`, `/r/{project}`, `/c/{token}`, `/pow.js` on the edge):
  - Each form body is read within 2 s before the request takes a slot, and form reads are
    counted before the read: 16 per source, 1024 per page family, so trickled forms can't hold
    most of the edge's 4096 connections and stall every tenant's `/v1/send`.
  - The unsubscribe pages have their own pools (form reads and page slots), so load on the
    re-subscribe and confirmation pages can't keep anyone from leaving.
  - A full re-subscribe queue answers "busy".
  - The pages send a strict CSP, `frame-ancestors 'none'`, `no-referrer` and `no-store`.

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
- **P0-MAIL-6** One project's sending can't pause another's, and a project's marketing can't
  automatically pause its transactional mail: jkbase's gate fires first, SES Tenants second, both
  scoped to the (project, stream).
- **P0-MAIL-7** Inbound POSTs are signed per project. A project's mail reaches only that project's
  app.
- **P0-MAIL-8** DKIM private keys leave the host only to the configured delivery backend, over its
  API.
- **P0-MAIL-9** Provider events are accepted only from jkbase's own configured topic, with a valid
  signature, fresh and not replayed, and are attributed to a project only by the stored provider
  message id.
- **P0-MAIL-10** Logs carry no message content.
- **P0-MAIL-11** Every `marketing` message carries a jkbase-injected one-click unsubscribe, and a
  send to an address unsubscribed from that list is refused at the gate. Unsubscribe tokens are
  unforgeable (random id + per-project MAC), a GET never unsubscribes, and an unsubscribe token
  never re-subscribes. No tenant call starts or completes a re-subscribe, and no admin path lifts
  one. A block lifts only by an Undo nonce returned to the unsubscribing request itself, or by a
  POST behind a link that jkbase mailed from its own address to the recipient after the recipient
  asked on jkbase's page; neither secret is ever sent to the tenant, and a confirmation appears on no tenant surface (§4(e)). A tenant can cause at most one
  jkbase-worded confirmation per (project, address) per 30 days, within a daily cap set only by
  the project's own sending. Confirmations go out on the requesting project's own marketing SES
  tenant and count only in its gate, so no complaint or bounce can stop or slow confirmations for
  another project, and an eligible request is queued, never silently dropped. An
  "unsubscribe from all" blocks every list, including ones created later, until the recipient lifts
  it or adds a per-list exception, and a newer "all" overrides every earlier exception.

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
the MX going live. The per-IP connection caps and RCPT-time rejection keep the cost
per junk connection near zero.

## 8. Testing

- **Unit:** the SMTP state machine (smuggling vectors: bare LF, `<LF>.<LF>`, `<CR>.<CR>`, mixed;
  oversized lines; pipelining floods; RCPT limits; `SIZE` enforced mid-DATA), policy (From alignment,
  subdomains, duplicate From/Sender, multi-mailbox From, encoded-word tricks, `X-SES-*` and `Bcc`
  stripping, suppression, caps, pause), DKIM rotation between `jk1`/`jk2`, SNS verification (real AWS
  test vectors, plus a validly signed message from a **foreign topic** that must be rejected, replays,
  and a hostile `SubscribeURL`), HMAC signing, forged `Authentication-Results` stripping.
- **Marketing (§4(l)):** token round-trip and tamper/forgery rejection, GET has no side effect,
  POST and mailto both unsubscribe, unsubscribed sends dropped per list and for "all", case-folded
  matching. Undo: works once within 10 minutes; none offered on an already-unsubscribed scope; a
  later unsubscribe voids it; a replayed leaked token can't revert the recipient's own unsubscribe.
  Re-subscribe: an unsubscribe token can't lift a block; the form answers identically and sends
  nothing for a subscribed, suppressed or other-project address; one confirmation per (project,
  address) per 30 days however many list names are used; the confirmation's From, envelope sender
  and absence of Reply-To are jkbase's, and an auto-reply quoting its link reaches only jkbase's
  discard; GET on the link changes nothing; only ticked scopes lift; the link is single use and
  expires; the form's response is the same in content and timing whether or not mail is sent. Caps:
  the 21st eligible request in 24 hours (small project) waits in the queue, keeps its place, is
  sent the next day and only then uses up the 30-day allowance; the cap follows 1% of 30-day
  marketing reach and ignores complaints; a paused marketing stream holds the queue and loses
  nothing; the page's wait estimate is identical for any address; confirmations use `prj-…-mk`,
  their complaints count in that project's gate and in no other project's, and their events never
  reach the tenant's webhook; a confirmation complaint suppresses only that address; a missing,
  reused or wrong-request proof of work is refused, and a busy source gets a harder puzzle, not a
  refusal. A no-op unsubscribe POST voids outstanding Undo nonces. A confirmation shows up on no
  tenant surface (`[mail.events]`, `jkbase mail log`, console log, `mail_sent`/`mail_bytes`, rate
  caps, suppression list) and doesn't use the project's daily send cap; a confirmation complaint stops confirmations to that address for 180 days; a tenant send
  with a From under `m.{domain}` is refused. The re-subscribe page is byte-identical whatever the
  queue holds; the tenant's shown complaint rates exclude confirmations; a request inside an
  address's 30-day window is held, not dropped.
  "All": re-subscribing to a list under "all" lets that list through and no other; a newer
  "all" blocks it again. Stream-scoped pause (marketing complaints leave transactional sending), the
  bulk-on-transactional flag.
- **Integration with `CaptureBackend`:** API send → queue → capture, with crash-restart mid-queue
  (nothing lost, nothing sent twice past the provider idempotency window).
- **On-box e2e (real microVM):** a test app with `[mail.inbound]`. Inject with `swaks` at `:25` →
  signed POST arrives, app verifies it. App sends via `172.16.0.1:587` and via the API →
  `CaptureBackend` has the DKIM-signed message. A tenant VM's direct `:25` egress is dropped.
- **SES spike (S1), against a real SES sandbox account:** tenant creation (two per project), BYODKIM
  through the CNAME to our record under `m.jkbase.app`, DKIM coverage of `List-Unsubscribe`, custom MAIL FROM via CNAME, event delivery via SNS, auto-pause behaviour.
- **Adversarial review** before merge (CLAUDE.md: hardening work is reviewed adversarially),
  briefed with §5.

## 9. Implementation outline

| Step | Content | Lands as |
|---|---|---|
| M0 | Drop tenant `tcp/25` egress (§2.1) | own small PR, first |
| S1 | SES spike: confirm §1.3 and §4(c) assumptions | **done 2026-12-14**, results in §1.3 |
| M1 | Mail domains, DKIM keys, mail keys, `DnsProvider` + Cloudflare reconciler for `m.jkbase.app` (D7), `jkbase mail domain/key` | PR; as built in §4(c) |
| M2 | `jkbase-mail` process + unit, local-socket protocol, HTTP send API, policy, spool, `DeliveryBackend` + `SesBackend` + `CaptureBackend`, SNS events, suppression, reputation gate, approval flow, metering | **done**: merged in PR #156 (2026-12-15), not deployed; the live SES sandbox send passed through the SQS event path (as built in §4(f)) |
| M3 | VM submission on `172.16.0.1:587` | **built** in PR #164 (as built in §4(d)); not deployed, the socket unit not installed |
| M4 | Inbound MX: socket-activated `:25`, SMTP-in, `mail-auth`, recipient rules, inbound spool, signed dispatch, `[mail.*]` config | **done**: merged in PR #161 (2026-12-15, `07df3f7`), not deployed, `:25` not opened (as built in §4(h)) |
| M2b | Marketing stream (§4(l)): `stream`/`list` fields, second SES tenant + configuration set, per-stream gate, unsubscribe endpoint + mailto (`unsub.m.` MX), Undo nonce, recipient-started re-subscribe page + jkbase-sent confirmation (per-project queue and cap; first check SES lets one identity join thousands of tenants), per-list unsubscribe store with "all" exceptions, gate check, events | **done**: PR #160 (2026-12-15), not deployed. The live SES sandbox proof covered the -mk tenant, one-click unsubscribe, the PoW re-subscribe, a confirmation sent on -mk from `unsub.`, and per-stream events (as built in §4(l)). The mailto address and its MX wait for M4 (`--mail-inbound-mx`); the MX receives the mailto unsubscribe since PR #168 (§4(h) "As built in M4") |
| M5 | Console Mail tab, JS SDK, docs page | PR |
| M6 | Prod activation: SES production access (with this doc's §4(f) as the abuse statement), OVH firewall `:25` inbound, the zone-scoped Cloudflare token, DNS (`mx` A record), the AWS event path exactly as listed in §4(f) "As built in M2": topic `jkbase-mail-events` with `SignatureVersion=2` (the edge refuses v1), queue `jkbase-mail-events` (policy: `sqs:SendMessage` only from the topic via `aws:SourceArn`) with 14-day retention (raise it from the 4 it was created with) and DLQ `jkbase-mail-events-dlq` (`maxReceiveCount` 5), the `jkbase-mail-send` SQS statement, and the unit's `--sqs-queue-url`, plus alarms on the DLQ's depth and on the events queue's `ApproximateAgeOfOldestMessage`, first tenants (Joe's projects, lost-conn). Turn on `--mail-inbound-mx` only once the MX is up and reachable on `:25`: from then on every marketing message names `u-{token}@unsub.<suffix>` and the reconciler publishes its MX, and the MX records those unsubscribes; with the flag on and the MX down, mailto unsubscribes wait in senders' queues. Steps, checks and undo: `docs/mail-activation-runbook.md` | ops |

M1 → M2 → M3 are sequential; M2b follows M2. M4 depends only on M1 and can run beside M2.
Phase 2 (mailboxes) is outlined in §12 and starts after M6.

## 10. Later

- `DirectMx` backend: dedicated IPs, PTR, warm-up, FBL registrations, signing on the host.
- Content spam scoring for inbound to apps: rspamd (Bayesian classifier included), sandboxed.
- Public submission on `:587` for apps outside jkbase (mailbox users get it in §12).
- A hosted list manager (subscribers, double opt-in) on top of §4(l).
- A delegated authoritative DNS server for `m.jkbase.app`, once jkbase runs on more than one box.

## 11. Decisions (Joe, 2026-12-14)

| # | Decision | Decided |
|---|---|---|
| D0 | Block tenant tcp/25 egress now, as its own PR (465/587 stay open) | **Done** (PR #150, live on prod) |
| D1 | Scope | **Phase 1: inbound-to-app + outbound transactional and marketing (opted-in newsletters, §4(l)). Phase 2: mailboxes (§12). Bulk mail never.** |
| D2 | Outbound through a pluggable `DeliveryBackend`; SES first, one SES tenant per project | **Yes** |
| D3 | Inbound delivered as a signed raw `message/rfc822` POST through the normal wake path | **Yes** |
| D4 | `jkbase-mail` as a separate sandboxed process (not inside jkbase-server) | **Yes** |
| D5 | VM submission on `172.16.0.1:587` with source-IP identity; AUTH optional but checked | **Yes** |
| D6 | All tenant outbound DNS records are CNAMEs into a jkbase-controlled zone | **Yes** |
| D7 | Who serves `m.jkbase.app` | **Cloudflare API** (zone-scoped token, reconciler from the control store). jkbase serves no public DNS until it runs on more than one physical box. |
| D8 | SES BYODKIM (jkbase-owned key given to SES) vs. SES Easy DKIM | **BYODKIM** |
| D9 | Size caps: 10 MiB outbound, 25 MiB inbound default | **Yes** |
| D10 | Spool on substrate `ControlStore` (redb) + `BlobStore` (local FS), vs. plain redb/files | **Substrate** |
| D11 | Who may send | **Off for every project, including all free accounts. Admin-approved only; at launch only Joe's projects and lost-conn.** |
| D11a | Daily cap after approval | **200/day**, raised by admin |
| D12 | AWS account and SES region | **Account 315720995216** (exists, billing on; admin IAM user `joe` with MFA). Region **`ca-central-1`** (S1: Tenants available). |
| D13 | Inbound retry window to a down app: 3 days | **Yes** |
| D14 | DNSBL for inbound | **None.** Open-source content filtering (rspamd's Bayesian classifier, Stalwart's filter) later. |
| D15 | PHI | **No BAA, now or planned.** The ToS excludes PHI; not aimed at Apex. |
| D16 | How an unsubscribed recipient gets back on a list | **Capped confirmations** (§4(l)): recipient-started form with a proof-of-work challenge; only addresses the project mailed; one per address per 30 days; sent on the project's own marketing SES tenant and counted in its own gate (no shared tenant or breaker); per-project cap max(20, 1% of 30-day marketing reach), requests queued, never dropped. A bounce or complaint on a confirmation blocks the address from confirmations platform-wide; the resulting leak (a tenant can infer the address complained about another project's confirmation) accepted 2026-12-15, beside the gate-outcome probe. |


## 12. Phase 2: mailboxes (decisions settled; detailed design next)

Real mailboxes (`alice@acme.example` read in Apple Mail, Thunderbird or a phone) for a project's
domains. Built on **Stalwart**, the Rust mail server (IMAP4rev2, JMAP, CalDAV/CardDAV, a learning
spam filter).

### 12.1 The key idea: one Stalwart per project, in its own microVM

Stalwart's multi-tenancy (tenant isolation, per-tenant quotas, branding) is in its commercial
Enterprise edition. jkbase doesn't need it: **the microVM is the tenant boundary**, exactly as for
the dedicated DB VM (`managed-rhypedb-p2-design.md`). Each mail-enabled project gets a sibling `.mail`
VM running **our build of the AGPL Community edition**, changed to store its data durably in rhypedb
(§12.1.1), single-tenant, with its store on the project's RWO data disk. `enterprise` is one of
Stalwart's default features, so the build must use `--no-default-features` and never enable it.
One compromised or misbehaving instance reaches only its own project's mail, and no licence beyond
AGPL is needed. Because we modify it, AGPL §13 makes us offer the **complete source of the running
version** to *everyone who uses it over the network*. That includes someone who only has a mailbox
and never sees the console, so the offer goes where they meet the service: the IMAP, SMTP and JMAP
greetings or capabilities and the mailbox setup instructions (and the console's Mail pages, for project admins).
Spike S2 confirms the Community edition has everything a single-tenant instance needs (accounts,
aliases, quotas, the filter, JMAP) and its memory footprint per idle instance.

#### 12.1.1 Storage: rhypedb, in its own store (Joe, 2026-12-17)

Mailboxes are stored in **rhypedb, not RocksDB**: one storage engine to understand, fix and back up.

- **Embedded storage engine, not the database server.** Stalwart wants an ordered key-value store
  (reads, range scans both ways, atomic batches with value checks). The backend therefore links
  `rhypedb-storage` (`LsmTree`) into the Stalwart process. It doesn't use the typed object layer or
  the query language, so mail can't be browsed with rhypedb queries or in the console's DB tab.
- **Mail has its own store, never the project's database.** It reuses the managed DB's machinery
  (sibling VM, data disk, backups, wake), but a project needs no managed DB to have mailboxes. The
  app has full access to its own database: mail kept there could be read or deleted by any bug or
  break-in in the app, and `jkbase db drop` would take it. Apps that work with mail use JMAP, so
  Stalwart's permissions apply.
- **Message bodies** go in Stalwart's filesystem blob store on the same disk, not in the LSM tree.
  A backup must therefore capture both consistently. The managed DB's backup stream comes from
  `rhypedb-server`, which an embedded tree doesn't have, so mail needs its own: a tree snapshot
  (`LsmTree::snapshot_to`), then the body files it refers to.
- **We carry a fork.** Upstream takes neither new features nor AI-written code (its
  `CONTRIBUTING.md`), so the backend is ours to rebase on every release, security fixes included.
  The change stays small and additive: one backend module, its arms in the `Store` dispatch, a
  data-store type in the settings schema and the bootstrap defaults, and an error event. Upstream's
  backend tests aren't published, so we need our own.
- **Message bodies must reach the disk.** Upstream's filesystem blob store writes a new body without
  an fsync, so a VM crash could keep a message's metadata and lose its text after we accepted it. The
  fork writes to a temporary file, syncs it, renames it and syncs the directory.
- **Needed from rhypedb:** range scans between arbitrary bounds in both directions, and a
  transactional range delete. Until the second lands, a standalone range delete runs as several
  transactions. A range cleared inside a write batch always stays in that batch's transaction.
- **Keys** are escaped by the backend, because rhypedb's bounded scans need keys where none is a
  prefix of another, and Stalwart's aren't.
- **Before real mail:** the same operations run against RocksDB and rhypedb and compared, crash
  tests at every durability point, and a restore from backup. RocksDB is only ever a test reference.

### 12.2 How it plugs into Phase 1

- **Approval:** mailboxes need the project's mail approval (§4(f), MB2), the same row as the rest
  of mail; a revoke stops them like everything else.
- **Inbound:** jkbase-mail stays the only MX. For a domain with mailboxes, an accepted message is
  relayed over LMTP to the project's `.mail` VM through the wake path, carrying jkbase's
  `Authentication-Results` (the VM trusts only jkbase's, stripped and re-added as in §4(h)).
  Recipient checks at RCPT time ask the project's mailbox list, so P0-MAIL-3 holds.
- **Outbound:** each Stalwart's only route out is jkbase-mail on `172.16.0.1:587` (its smarthost),
  so P0-MAIL-1/2/6, approval, caps, suppression and the reputation gate apply unchanged, with a new
  `personal` stream beside transactional and marketing. The `.mail` VM is admitted on `:587` as a
  third kind of sender (today only app VMs are; §4(a) refuses others). Per-mailbox caps can't rest
  on source IP alone, since every mailbox shares the VM's address, and the VM is tenant-controlled.
  So jkbase enforces the per-project caps itself, and per-mailbox limits are Stalwart's, defence in
  depth only. Two things must be settled before SES carries mailbox mail:
  - **Complaints.** One copy per recipient (§4(f)) is right for transactional mail, not
    necessarily here: a person writing to six colleagues is one message, and blocking their future
    mail to an address because of one report is worse than in bulk mail. Suggested for `personal`:
    one submission to everyone, and a complaint that could be any of several people counts once and
    suppresses nobody. The stream needs its own suppression and gate rules.
  - **`Message-ID`.** SES replaces it, so the copy in the user's Sent folder has a different id
    from the one recipients get and reply to, which breaks threading by `In-Reply-To`. Either the
    Sent copy takes SES's id after submission, or `personal` mail goes out another way.

  Forwarding and auto-replies would relay inbound spam out through SES. Phase 2 needs
  SRS and ARC for forwards, caps on both, and no forwarding of mail that failed DMARC.
- **Spam:** Stalwart's built-in filter (including its Bayesian classifier, trained per mailbox by
  moving mail to Junk) runs on the LMTP path. This is the open-source filtering D14 points to.

### 12.3 What's new and hard

- **Public client ports.** IMAPS 993 and submission 465/587 from the internet, which jkbase has no
  L4 TCP ingress for today. The host terminates TLS (SNI on 993/465; STARTTLS on 587 handled by the
  host before anything reaches the VM), using the tenant's `imap.`/`smtp.` names on the same ACME
  path as sites, then forwards to the VM over its TAP. The client's AUTH then happens inside the
  forwarded session, so Stalwart checks the credential, and the host only rate-limits by IP and
  counts failures by the username it sees. The exact hand-off (plaintext over TAP vs. re-wrapped TLS,
  and how Stalwart learns the client IP, e.g. PROXY protocol) is for the detailed design. These ports are a credential-stuffing target:
  per-IP and per-account auth rate limits at the host, app passwords, and lockout events.
- **Always-on VMs.** IMAP IDLE and push keep a client connected, so a `.mail` VM with active users
  rarely hibernates. That's a capacity cost per mail-enabled project, which decides pricing and the
  memory budget (S2 measures it).
- **Mail is precious data.** Backups on the managed-DB schedule and storage, from mail's own snapshot
  (§12.1.1), storage counted
  against the project's quota, and export (mbox/JMAP) so a tenant can leave.
- **Webmail.** Stalwart has an admin web UI but no full end-user webmail, and none is planned
  (MB4): native clients only. Mailbox management for tenants is the console's job (§12.5).
- **Autoconfig / autodiscover** records and SRV records so mail clients set themselves up.

### 12.4 Decisions for Phase 2 (all settled)

| # | Decision | Outcome |
|---|---|---|
| MB1 | Stalwart Community per project VM, vs. one Enterprise instance with multi-tenancy | **Decided (Joe, 2026-12-21): per-project VM**: VM isolation, no commercial licence |
| MB2 | Who can have mailboxes | **Decided (Joe, 2026-12-21): two levels.** A jkbase admin approves which projects get mail at all: mailboxes, and any other managed mail, inbound to the app included, not only outbound. Inside an approved project, the project's own admins create and manage its mailboxes in the console (§12.5), |
| MB3 | Public client ports terminated on the host (TLS) and forwarded to the VM | **Decided (Joe, 2026-12-21): yes** |
| MB4 | Webmail | **Decided (Joe, 2026-12-21): none, and none planned**; native clients only. The AGPL source offer (§12.1) still goes in the protocol greetings and setup instructions |
| MB5 | Calendars/contacts (CalDAV/CardDAV), which Stalwart also serves | **Decided (Joe, 2026-12-21): on from the start.** How CalDAV/CardDAV (HTTPS) reach the VM is for the detailed design |
| MB6 | What Stalwart stores mail in | **Decided (Joe, 2026-12-17): rhypedb**, embedded, in a store separate from the project's database (§12.1.1) |

**MB2 changes Phase 1** (built; §4(f)). Before it, only outbound waited for approval (D11): any
project could add a mail domain and receive inbound mail to its app (M4) unapproved. Now adding a
mail domain, inbound and outbound all need the project to be approved for mail first; outbound
approval stays a separate, later step (a design choice, not part of MB2 itself), because sending
carries the platform's reputation.

### 12.5 Managing mail in the console

Mailboxes are only usable with a UI, so the console gets a **Mail** section per project, backed by
the control API and mirrored by `jkbase mail` in the CLI. It also carries Phase 1's tenant-facing
settings: M5's console tab, not built yet.

What it covers is a proposal, to be settled in the detailed design:

- **Project admins** (approved projects only): add and remove mailboxes and aliases;
  reset passwords and issue app passwords for native clients; set per-mailbox storage limits; see
  each domain's DNS status; export a mailbox (mbox/JMAP); calendar and contact sharing; and the
  Phase 1 settings (send keys, unsubscribe, events).
- **jkbase admins**: approve or revoke a project for mail, approve outbound, lift complaint
  suppressions, raise mailbox counts, and see which projects run `.mail` VMs and their memory.
- **Stalwart's own admin UI is never exposed to tenants.** It controls the whole server
  (listeners, relaying, storage), and tenants are untrusted. The jkbase server drives each
  instance's management API with a fixed allowlist of operations (create mailbox, set password,
  add alias, set quota, and so on), and the console and CLI reach only that. The full Stalwart UI
  stays reachable by jkbase admins alone, for debugging.
