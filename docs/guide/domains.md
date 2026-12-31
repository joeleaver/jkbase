# Routing & custom domains

Routes send paths (or hosts) to a **server** or a **function**:

```toml
# Top-level — must come before any [table] header (it's a bare key on the project).
domains = ["example.com", "www.example.com"]

[routes]
"/api/*"   = { service = "server",   name = "api" }
"/hello/*" = { service = "function", name = "hello" }
```

`service` is either `"server"` or `"function"` (the only two honored values — anything else, and the
route silently doesn't exist); `name` matches a `[servers.*]`/`[functions.*]` key. When several
routes match, the **longest** prefix wins — `"/api/projects/*"` beats `"/api/*"`. Static sites are
routed by their own `prefix`/`domain`, not through `[routes]`, and the same rule settles a route
against a site: a site at `/docs` serves `/docs/…` under a `"/"` route, while a route and a site at
the same prefix go to the route.

Or attach domains imperatively with `jkbase domain add` (handy for `_acme-challenge` /
TXT-verification flows). `--site <name>` binds a domain to one site within a multi-site project.

## Wildcard domains

Register `*.sub.example.com` and **every single label under it** — `abc.sub.example.com`,
`build-4812.sub.example.com`, … — routes to your project with the original `Host` header intact, so
one server can serve a fresh origin per upload/tenant/preview without an API call per name:

```bash
jkbase domain add '*.play.example.com'          # quote it: the shell would glob a bare *
```

It prints the three DNS records to create (at your DNS provider, in `example.com`'s zone):

| Record | Type | Value | Why |
|---|---|---|---|
| `_jkbase-challenge.play.example.com` | TXT | `jkb_…` (printed) | Proves you own the **base** `play.example.com` — the same check as a custom domain |
| `_acme-challenge.play.example.com` | CNAME | `<random>._acme-delegation.<platform>` (printed) | Lets the platform answer the ACME DNS-01 challenge for the `*.play.example.com` certificate. **Keep it** — renewals use it |
| `*.play.example.com` | A / AAAA | the jkbase server's IP | The traffic. Prefer A/AAAA (see the CNAME caveat below) |

**CNAME caveat.** A *wildcard CNAME* for `*.play.example.com` also answers every other lookup under
the base that has no explicit record — including the TXT at `_jkbase-challenge.<anything>.play.example.com`
that proves ownership of an exact host there. Whoever can publish TXT at the CNAME's target can
therefore claim hosts under your wildcard. So: use A/AAAA; or CNAME only to a name in a zone you
control; or to your `<project>.<platform>` host — tenants can't publish TXT there (the platform
publishes none).

Then `jkbase domain verify '*.play.example.com'`. Verification checks the TXT **and** the CNAME; the
domain then reads `pending` (`https provisioning`) until its certificate is issued (a minute or two),
then `active`. If issuance keeps failing (typically: the `_acme-challenge` CNAME was removed or
changed, or a CAA record forbids Let's Encrypt), the platform backs off and eventually stops trying,
and the domain shows `https failed`; fix DNS and run `verify` again to retry. Renewals of a cert that
is already serving never stop for good — they keep retrying on backoff.

Certificate orders are metered, because every one spends the platform's shared ACME account: each
account gets 20 orders per 24 h across all its custom and wildcard domains (issuance, renewals and
failures alike — removing and re-adding a domain doesn't refund them). Past that, the domain shows
`https failed` with the time it will retry. Or declare it in `jkbase.toml` (`domain = "*.play.example.com"` on a site, or in
`domains = [...]`) and run `verify` after the deploy.

Rules:

- **Single level only** (RFC 6125). `*.play.example.com` matches `abc.play.example.com` — not
  `play.example.com` itself and not `a.b.play.example.com`. Register those separately if you want them.
- **Exact wins.** An exact domain — yours or anyone's, registered before *or after* the wildcard —
  always takes precedence over it. Platform subdomains (`*.jkbase.app`) are never wildcard-routed.
- **What you can't register:** anything on or under the platform domain (it would shadow `api.`,
  `storage.`, `console.`, the `*.db.` zone, …); a base with fewer than two labels (`*.com`) or a
  registry suffix (`*.co.uk`, `*.github.io`); nested or partial wildcards (`*.*.example.com`,
  `a.*.example.com`, `ab*.example.com`); and a wildcard whose base another account has verified as an
  exact domain (or vice versa). A wildcard itself is unique, like any domain.
- **Claims and limits.** An account may hold up to 5 *unverified* wildcards and 20 in total (the
  operator can change the total with `MAX_WILDCARD_DOMAINS_PER_TENANT`). An unverified claim by
  another account never locks you out: `domain add` still hands you **your** records (they're fixed
  for your account and that name, so re-adding an unverified name never changes them), and whoever
  verifies DNS first owns it.
- **Removing it** (`jkbase domain rm '*.play.example.com'`) unroutes every host under it and deletes
  its certificate; nothing renews afterwards. **Then delete the `_jkbase-challenge` TXT and the
  `_acme-challenge` CNAME** (and the wildcard A/AAAA if nothing else uses it). Once a verified domain
  is removed, its old records no longer prove anything even for the account that removed it; re-adding
  it issues new ones. Leftover records only add confusion for whoever owns the name next.
- **Self-hosted without TLS** (local dev): no certificate is involved — the CNAME isn't needed, the
  TXT alone activates it, and it routes on the plain-HTTP proxy port. **With TLS**, wildcards need
  the platform's ACME DNS-01 backend (see [Self-hosting](../self-hosting.md)); the delegation zone
  defaults to `_acme-delegation.<domain>` (`ACME_DELEGATION_ZONE` to change it — it must sit under
  `--domain`, in the zone the DNS-01 backend writes).

Design and threat notes: [`docs/wildcard-domains.md`](../wildcard-domains.md).
