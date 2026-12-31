# jkbase

**Your own little cloud, minus the part where you pay someone else's yacht payment.**

jkbase is a self-hostable platform for shipping **static sites**, **server apps** (built from
source), **WASI functions**, and **raw UDP services** — with a **managed database** and
**S3-compatible object storage** built in, plus **mail**, for your app and for people. Every
project gets its own [Firecracker](https://firecracker-microvm.github.io/) microVM. Not a container. A real VM, with
its own kernel, booted in ~125ms. Your neighbors can't read your secrets because they're in a
different machine entirely. Blast radius: one.

You push source; the platform builds it **server-side** in a sealed, network-fenced microVM (no
Docker on your laptop, no `node_modules` on your conscience), and serves it on HTTPS. Bun, Node,
Rust, Python and Go all build straight from source; bring-your-own-Dockerfile is the escape hatch
for when you have Opinions.

There are two ways to read this README:

- **"I want to deploy something"** → [Quickstart](#quickstart). You'll be live in four commands,
  then [pick your app type](#what-you-can-deploy). Every topic has a [guide](docs/guide/README.md).
- **"I want to run the whole thing myself"** → [Self-hosting jkbase](#self-hosting-jkbase). Local
  box or remote server, your call.

---

## Quickstart

### Install the CLI

```bash
curl -fsSL https://jkbase.app/install.sh | sh    # Linux / macOS (x86_64 + arm64)
```

On Windows (PowerShell): `irm https://jkbase.app/install.ps1 | iex`. Both install a prebuilt binary
from [GitHub Releases](https://github.com/joeleaver/jkbase/releases) after checking its SHA-256;
set `JKBASE_VERSION=0.2.0` to pin a version or `JKBASE_INSTALL_DIR` to choose where it goes
(default `~/.local/bin`). From source instead: `cargo install --path crates/jkbase-cli`.

**Staying current:** `jkbase upgrade` replaces the binary with the latest release (`--check` only
reports). The platform advertises the CLI version that matches it, so after a command the CLI
mentions, at most once a day, when a newer one exists, and warns on every run if yours is too old
for the platform's API. `JKBASE_NO_UPDATE_CHECK=1` turns that off.

By default the CLI talks to `https://api.jkbase.app`. Running your own platform? Append
`--api https://api.your-domain.com` to any command (or set `JKBASE_TOKEN` and pass `--api`). Every
command that hits the control API takes `--api` — put it *after* the subcommand.

### 1. Get an account

On the hosted platform, sign up in the web console at `https://console.jkbase.app` (email +
password); it hands you an API token for CLI access. Then:

```bash
jkbase login --token YOUR_TOKEN   # or pipe the token on stdin; saved to ~/.jkbase/credentials
```

> `jkbase init you@example.com` is **different**: it bootstraps a brand-new platform and mints its
> **first admin**, so you only run it on a platform **you** just stood up (see
> [Self-hosting](#self-hosting-jkbase)). Against an already-running platform it returns `platform
> already initialized`.

### 2. Create a project

```bash
jkbase project create my-app
```

### 3. Add a `jkbase.toml`

```toml
[project]
name = "my-app"

[hosting]
public = "./dist"   # your built static files (./dist, ./build, ./public, …)
spa = true          # set true if you use client-side routing
```

### 4. Deploy

```bash
jkbase deploy
```

Your site is live at `https://my-app.jkbase.app`. That's the whole trick.

---

## What you can deploy

Everything is declared in one `jkbase.toml` at your repo root and shipped with `jkbase deploy`. A
single project can combine as many of these as you like.

| You want… | Declare it with | Reached at |
|---|---|---|
| A **static site** (or several) | [`[hosting]` / `[sites.*]`](#static-sites) | `https://<project>.jkbase.app` (+ prefixes / subdomains) |
| A **server app** (Bun/Node/Rust/Python/Go, or a Dockerfile) | [`[servers.*]`](#servers) | routed by [`[routes]`](#routing--custom-domains) |
| A **function** (Rust or JS/TS → `wasi:http`) | [`[functions.*]`](#functions-wasi-components) | `…/functions/<name>` or a `[routes]` entry |
| A **managed database** (RhypeDB) | [`[database]`](#managed-databases-rhypedb) | loopback in-VM; TLS reach-plane from outside |
| A **raw UDP service** (game / voice / custom protocol) | [`[l4.*]`](#raw-udp-services) | `<host-ip>:<allocated-port>` |
| **Object storage** (S3-compatible) | nothing: [it's always on](#object-storage-s3-compatible) | `https://storage.jkbase.app` |
| **Public files**, with a CDN for the big ones | [`[storage.public]`](#public-files-and-the-cdn) | `https://<project>.files.jkbase.app/<bucket>/<key>` |
| **Mail** from and to your app, and **mailboxes** for people | [the console or the CLI](#mail-and-mailboxes) | your own domain |

Every key is in the [`jkbase.toml` reference](docs/guide/jkbase-toml.md).

---

## Static sites

Point `hosting.public` at your build output and call it a day:

```toml
[hosting]
public = "./dist"
spa = true   # client-side routing → fall back to index.html
```

One project can hold several sites, each at its own prefix, subdomain or domain, with response headers
of its own. Rust/WASM frontends can be built server-side with Trunk. Text, scripts and WASM go out
compressed without any setup.

→ [Static sites](docs/guide/static-sites.md)

## Servers

Point at a directory of source; the platform detects the language, builds it in a sealed microVM and
runs it:

```toml
[servers.api]
source = "./api"
port   = 3000   # what your app listens on

[routes]
"/api/*" = { service = "server", name = "api" }
```

Bun, Node, Rust, Python and Go build from source; a Dockerfile is the escape hatch. Monorepos work, and
only what changed is rebuilt. What an app must keep goes on a [data disk](docs/guide/disks.md).

→ [Servers](docs/guide/servers.md) · [Data disks](docs/guide/disks.md)

## Functions (WASI components)

Small handlers in Rust or JS/TS, compiled server-side to a `wasi:http` component, run on a request or on
a cron schedule, with outbound HTTP and the project's own bucket:

```toml
[functions.hello]
source   = "./functions/hello"
schedule = "*/5 * * * *"       # optional
```

Functions are the youngest of the app types; expect rough edges.

→ [Functions](docs/guide/functions.md)

## Managed databases (RhypeDB)

Add a table and your project has a database: private to its VM, backed up every night, reachable from
your laptop through `jkbase db proxy`, with search and optional per-user rules.

```toml
[database]
schema = "schema.rhype"
```

→ [Managed databases](docs/guide/databases.md)

## Raw UDP services

A game server, a voice server, your own protocol: the first datagram wakes the VM, silence puts it to
sleep.

```toml
[l4.voice]
proto      = "udp"
guest_port = 9987   # your service binds 127.0.0.1:9987; the platform picks the public port
```

→ [Raw UDP services](docs/guide/udp-services.md)

## Object storage (S3-compatible)

Every project has S3-compatible buckets at `https://storage.jkbase.app`. Issue a key and point any AWS
SDK at it:

```bash
jkbase access-key issue
```

→ [Object storage](docs/guide/object-storage.md)

### Public files and the CDN

Objects are private until you name a bucket, or prefixes in it, as public. They are then served at
`https://<project>.files.jkbase.app/<bucket>/<key>` without waking your VM. For large downloads an
operator can put a project's files on a CDN, within a monthly budget.

→ [Public files and the CDN](docs/guide/public-files.md)

## Mail and mailboxes

On your own domain, with SPF, DKIM and DMARC records made for you to copy:

- **Your app sends**: receipts, sign-in links, newsletters to people who asked for them. Over HTTP or
  SMTP, with bounces and complaints handled. → [Sending mail](docs/guide/sending-mail.md)
- **Your app receives**: mail to an address arrives as a signed request.
  → [Receiving mail](docs/guide/receiving-mail.md)
- **People have mailboxes**: any mail program over IMAP and SMTP, with calendars and contacts. There is
  no webmail. → [Mailboxes](docs/guide/mailboxes.md)

A platform operator approves each project before it can use mail, and again before it can send. Bulk mail
to people who didn't ask is never allowed.

## Backups

Databases, object storage and mail are copied off the server, encrypted. An app's data disk joins them
when you switch that on. Static sites and code aren't copied: deploy them again.

→ [Backups](docs/guide/backups.md)

## Routing & custom domains

`[routes]` sends paths to servers and functions; everything else is answered by your sites:

```toml
[routes]
"/api/*" = { service = "server", name = "api" }
```

```bash
jkbase domain add www.example.com      # prints the DNS records
jkbase domain verify www.example.com
```

Certificates are issued and renewed for you, for wildcard domains (`*.play.example.com`) too.

→ [Routing and domains](docs/guide/domains.md)

## Managing secrets

```bash
jkbase secret set STRIPE_KEY=sk_live_...
jkbase restart                 # apply it now, no rebuild
```

→ [Secrets](docs/guide/secrets.md)

## Deploying

`jkbase deploy` from your machine, `git push jkbase main`, or a GitHub Actions workflow. Every deploy is
a version; `jkbase rollback` goes back to an earlier one.

→ [Deploying](docs/guide/deploying.md)

## Web console

`https://console.jkbase.app` does most of this in a browser: deployments, logs, secrets, domains, usage,
files, the database, mail.

→ [The console](docs/guide/console.md)

## Reference

- [`jkbase.toml` reference](docs/guide/jkbase-toml.md)
- [CLI reference](docs/guide/cli.md)
- [Quotas and limits](docs/guide/quotas.md)

---

## Self-hosting jkbase

So you want to run the whole circus yourself. Respect. jkbase boots real microVMs, so the host needs
**KVM**: a bare-metal Linux box, or a VM/VPS with **nested virtualization** enabled. Today the host
tooling is **Debian/Ubuntu only**.

```bash
# a development box: a fresh checkout to a working build + runtime
./tools/dev deps && ./tools/dev all

# a production server, from your workstation (the SSH target needs passwordless sudo)
./tools/provision.sh you@your-server.example.com
```

DNS, certificates, toolchains, updates, and the features that are off until you set them up (mail, the
files address, the CDN, off-server backups): [Self-hosting](docs/self-hosting.md). All operator and
design documents are listed in [docs/README.md](docs/README.md).

---

## How it works

A single `jkbase-server` process is the control plane, the reverse proxy, and the orchestrator. It
terminates TLS, maps the request's `Host` to a project, wakes that project's VM if it is asleep (~125ms)
and forwards the request; once the operator switches it on (the hosted platform has), it answers static
files itself. Each project's VM has a layered, read-only root
filesystem and, if it needs one, a data disk of its own. Mail runs in a process of its own beside it, and
mailboxes in a VM of their own per project.

→ [How it works](docs/guide/how-it-works.md), including what happens to requests when a VM stops

### Why microVMs instead of containers?

Because "all tenants are untrusted" is a load-bearing assumption here, not a slogan. A shared kernel
is a shared fate; a hypervisor boundary is not. Every project boots its own kernel under Firecracker,
builds run in sealed VMs with **default-deny egress** (a build can reach pinned package
registries and nothing else — no SSRF into your control plane) and a **fetch-then-seal** model (the
host tears the network down before the offline compile), shared base layers are integrity-checked
with **dm-verity** (a poisoned shared layer can't ride into every tenant), and data disks are fenced
read-write-once so a restored or relocated VM can never scribble on a disk another VM still holds.
It's more moving parts than `docker run`. It's also a lot harder for tenant #2 to ruin tenant #1's
afternoon.

### Status

Single-host is the production configuration today, and everything above runs on it. Not there yet: a
browser-facing gateway and a console rules editor for the managed database, TCP for raw L4, and webmail.
The next infrastructure arc is the HA / multi-node cluster layer (the substrate seams are in place for it).

---

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option — the
standard Rust permissive combo. Use whichever suits you.

Unless you state otherwise, any contribution you intentionally submit for inclusion shall be
dual-licensed as above, with no additional terms.
