# Domains and routing

Every project is served at `https://<project>.jkbase.app`, and you can add more subdomains, your own domains and
wildcard domains. To add your own domain:

```bash
jkbase domain add www.example.com      # prints a TXT record
# at your DNS provider: add that TXT record, and point www.example.com at your project
jkbase domain verify www.example.com
jkbase domain list                     # status and HTTPS state
```

## Platform subdomains

A bare label is a subdomain of the platform and works at once, with nothing to verify:

```bash
jkbase domain add docs                 # https://docs.jkbase.app
```

Names the platform uses (`api`, `www`, `console`, `storage` and others) and names another account has are
refused.

## Your own domain

`add` prints the proof to publish. You also need a record that sends visitors to the platform:

| Record | Type | Value |
|---|---|---|
| `_jkbase-challenge.www.example.com` | TXT | `jkb_…` (printed) |
| `www.example.com` | CNAME | `my-app.jkbase.app` |

At the apex (`example.com`), where a CNAME isn't allowed, use A/AAAA records with the addresses
`my-app.jkbase.app` resolves to.

Point the traffic record **before** you run `verify`. The certificate is issued by Let's Encrypt over HTTP
(HTTP-01), so the name must already reach the platform, and any CAA record must allow `letsencrypt.org`.
`domain list` shows `(https provisioning)`, then `active`, or `failed` or `renewal-failed` with the reason. After
fixing DNS, run `verify` again to retry.

`jkbase domain rm www.example.com` removes a domain.

## Binding to one site

`--site <name>` binds a domain to one site of a [multi-site project](static-sites.md). Without it the domain
serves the whole project.

```bash
jkbase domain add blog.example.com --site blog
```

## Declaring domains in `jkbase.toml`

```toml
# Top-level: must come before any [table] header.
domains = ["example.com", "www.example.com"]

[sites.blog]
public = "./blog"
domain = "blog.example.com"      # or a bare label: "blog" → blog.jkbase.app
```

A deploy claims these names. Platform subdomains go live at once; your own domains still need their records and
`jkbase domain verify`. A name that is taken, reserved or malformed is skipped without an error, so check
`jkbase domain list` after the first deploy. Removing a name from the file doesn't remove the domain: use
`domain rm`.

## Routes

Routes send paths to a **server** or a **function**:

```toml
[routes]
"/api/*"   = { service = "server",   name = "api" }
"/hello/*" = { service = "function", name = "hello" }
```

`service` is `"server"` or `"function"` (with anything else the route silently doesn't exist); `name` matches a
`[servers.*]` or `[functions.*]` key. When several routes match, the **longest** prefix wins:
`"/api/projects/*"` beats `"/api/*"`. Static sites are routed by their own `prefix` and `domain`, not through
`[routes]`, and the same rule settles a route against a site: a site at `/docs` serves `/docs/…` under a `"/"`
route, while a route and a site at the same prefix go to the route. At most 1,024 routes.

## Wildcard domains

Register `*.play.example.com` and **every single label under it** (`abc.play.example.com`,
`build-4812.play.example.com`, …) routes to your project with the original `Host` header intact, so one server
can serve a fresh origin per upload, tenant or preview without a call per name:

```bash
jkbase domain add '*.play.example.com'          # quote it: the shell would expand a bare *
```

It prints the three DNS records to create (at your DNS provider, in `example.com`'s zone):

| Record | Type | Value | Why |
|---|---|---|---|
| `_jkbase-challenge.play.example.com` | TXT | `jkb_…` (printed) | Proves you own the **base** `play.example.com` |
| `_acme-challenge.play.example.com` | CNAME | `<label>._acme-delegation.<platform>` (printed) | Lets the platform answer the DNS-01 challenge for the certificate. **Keep it**: renewals use it |
| `*.play.example.com` | A / AAAA | the platform's IP | The traffic. Prefer A/AAAA (see below) |

**Careful with a wildcard CNAME.** A CNAME for `*.play.example.com` also answers every other lookup under the
base that has no record of its own, including `_jkbase-challenge.<anything>.play.example.com`. Whoever can
publish TXT records at the CNAME's target can then claim hosts under your wildcard. So use A/AAAA, or point the
CNAME only at a name in a zone you control, or at your `<project>.jkbase.app` host.

Then `jkbase domain verify '*.play.example.com'`. It checks the TXT **and** the CNAME; the domain reads
`pending` (`https provisioning`) until its certificate is issued (a minute or two), then `active`. If issuance
keeps failing (usually the `_acme-challenge` CNAME was changed or removed, or a CAA record forbids Let's
Encrypt), the platform backs off and eventually stops, and the domain shows `https failed`; fix DNS and run
`verify` again. Renewals of a certificate that is already serving never stop for good.

You can also declare a wildcard in `jkbase.toml` (`domain = "*.play.example.com"` on a site, or in
`domains = [...]`) and run `verify` after the deploy.

Rules:

- **One level only.** `*.play.example.com` matches `abc.play.example.com`, not `play.example.com` itself and not
  `a.b.play.example.com`. Add those separately.
- **Exact wins.** An exact domain, yours or anyone's, registered before or after the wildcard, takes precedence.
  Platform subdomains are never matched by a wildcard.
- **What you can't register:** anything on or under the platform's domain; a base with fewer than two labels
  (`*.com`) or a registry suffix (`*.co.uk`, `*.github.io`); nested or partial wildcards (`*.*.example.com`,
  `a.*.example.com`, `ab*.example.com`); and a wildcard whose base another account has verified as an exact
  domain (or the reverse).
- **Claims.** An unverified claim by another account doesn't lock you out: `domain add` still gives you your own
  records, and whoever verifies DNS first owns the name. Adding an unverified name again doesn't change your
  records.
- **Removing it** (`jkbase domain rm '*.play.example.com'`) stops routing every host under it and deletes its
  certificate. Then delete the `_jkbase-challenge` and `_acme-challenge` records, and the wildcard address
  record if nothing else uses it. Re-adding it issues new records.

## Limits

| | |
|---|---|
| Certificate orders (custom and wildcard) | 20 per account per 24 hours |
| Unverified wildcard domains | 5 per account |
| Wildcard domains in all | 20 per account (the operator can change it) |
| `domain verify` | rate limited: wait a few seconds if told to |

Every certificate order counts, failures and re-adds included, because they all come out of one shared
certificate account. Past the limit, the domain shows `https failed` with the time it will retry. The platform
also paces orders overall.

## Self-hosting

On a self-hosted platform the address is your own domain instead of `jkbase.app`. Without TLS (local
development) there is no certificate: the TXT alone activates a domain, and no CNAME is needed. Wildcards with
TLS need an ACME DNS-01 backend (see [Self-hosting](../self-hosting.md)); the delegation zone defaults to
`_acme-delegation.<domain>` (`ACME_DELEGATION_ZONE` changes it). Design notes:
[`wildcard-domains.md`](../wildcard-domains.md).

## What isn't there

- No DNS hosting: you keep your zone where it is.
- No certificates of your own, and no redirects between domains.
