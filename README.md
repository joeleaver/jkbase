# jkbase

**Your own little cloud, minus the part where you pay someone else's yacht payment.**

jkbase is a self-hostable platform for shipping **static sites**, **server apps** (built from
source), **WASI functions**, and **raw UDP services** — with a **managed database** and
**S3-compatible object storage** built in. Every project gets its own
[Firecracker](https://firecracker-microvm.github.io/) microVM. Not a container. A real VM, with
its own kernel, booted in ~125ms. Your neighbors can't read your secrets because they're in a
different machine entirely. Blast radius: one.

You push source; the platform builds it **server-side** in a sealed, network-fenced microVM (no
Docker on your laptop, no `node_modules` on your conscience), and serves it on HTTPS. Bun, Node,
Rust, Python and Go all build straight from source; bring-your-own-Dockerfile is the escape hatch
for when you have Opinions.

There are two ways to read this README:

- **"I want to deploy something"** → [Quickstart](#quickstart). You'll be live in four commands,
  then [pick your app type](#what-you-can-deploy).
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

| You want to deploy… | Declare it with | Reached at |
|---|---|---|
| A **static site** (or several) | [`[hosting]` / `[sites.*]`](#static-sites) | `https://<project>.jkbase.app` (+ prefixes / subdomains) |
| A **server app** (Bun/Node/Rust/Python/Go, or a Dockerfile) | [`[servers.*]`](#servers) | routed by [`[routes]`](#routing--custom-domains) |
| A **function** (Rust or JS/TS → `wasi:http`) | [`[functions.*]`](#functions-wasi-components) | `…/functions/<name>` or a `[routes]` entry |
| A **managed database** (RhypeDB) | [`[database]`](#managed-databases-rhypedb) | loopback in-VM; TLS reach-plane from outside |
| A **raw UDP service** (game / voice / custom protocol) | [`[l4.*]`](#raw-udp-services) | `<host-ip>:<allocated-port>` |
| **Object storage** (S3-compatible) | nothing — [it's always on](#object-storage-s3-compatible) | `https://storage.jkbase.app` |

The full annotated `jkbase.toml` is in the [configuration reference](#jkbasetoml-reference).

---

## Static sites

Point `hosting.public` at your build output and call it a day:

```toml
[hosting]
public = "./dist"
spa = true   # client-side routing → fall back to index.html
```

Files are served the way Apache or nginx would serve them: a folder serves its `index.html`
(or `index.htm`, or `index.shtml`), `/docs` redirects to `/docs/`, and names with spaces or
other escaped characters work. `.shtml` pages are served as HTML; server-side includes in
them are not processed.

### Multi-site hosting

Several static directories, one project, prefix routing — and each site can claim its own
subdomain or custom domain:

```toml
[sites.docs]
public = "./docs/build"
prefix = "/docs"
# domain = "docs"               # → docs.jkbase.app, or a full "docs.example.com"

[sites.blog]
public = "./blog/out"
prefix = "/blog"
spa = true
```

A committed site **must** set `public` (a site with no `public` and no `build` is rejected at
deploy, so you can never accidentally publish your whole source tree). Longest matching `prefix`
wins, at a path-segment boundary: `/docs` serves `/docs` and `/docs/…`, never `/docsearch`.

A site with a `domain` is that host's **root** — it serves the whole host. Other sites still mount
on that host at their own `prefix` if they're bound to the **same** domain or to **none**, so one
origin can carry an app plus a separately built sub-app:

```toml
[sites.studio]               # https://playweft.jkbase.app/…
public = "./studio/dist"
spa = true
domain = "playweft"

[sites.play]                 # https://playweft.jkbase.app/play/… (its own SPA fallback)
build = "trunk"
source = "player"
prefix = "/play"
spa = true
```

A site bound to a *different* domain is never served on this host.

### Response headers

A site can send response headers of its own, for the whole site and per path within it:

```toml
[sites.play.headers]                  # every answer of this site
"Cross-Origin-Opener-Policy" = "same-origin"
"Cross-Origin-Embedder-Policy" = "require-corp"

[sites.play.headers."/embed/*"]       # /embed and everything below it
"Cross-Origin-Resource-Policy" = "cross-origin"

[sites.play.headers."/popup.html"]    # exactly this path
"Cross-Origin-Opener-Policy" = "unsafe-none"
```

With the `[hosting]` shortcut the tables are `[hosting.headers]` and `[hosting.headers."/path"]`.

(The first two headers are what lets a page use threads, `SharedArrayBuffer` and wasm workers:
`crossOriginIsolated` is then `true`. They also stop the page from loading other origins' files that
don't allow it and cut its link to sign-in popups, so no site gets them unless it asks.)

- **Paths** are matched against the address the visitor asked for, *below the site's `prefix`*: for a
  site at `/play`, `"/embed/*"` covers `/play/embed/…`. On a host bound with
  `domain`, the site bound to it (with several, the one with the shortest `prefix`) is the root, so
  its paths are the whole address; the others keep their `prefix` there. `"/"` is only the site's own address, not `/index.html`. Write a
  path as the file is named (`"/my file.js"`, no `%20`); a trailing `/` makes no difference; `*` is
  only allowed as the last part.
- **Which rule wins:** all rules that match apply together. When several set the same header, the most
  specific one wins: an exact path, then the deepest folder, then the site's own table.
- **Which answers:** every answer from the site's files, whatever the status: pages, the SPA fallback,
  partial (206) and unchanged (304) answers, folder redirects, 404 and other errors. Servers and
  functions set their own headers.
- **Refused at deploy**, naming the header: what jkbase sets itself (`Content-Type`, `Content-Length`,
  `Content-Encoding`, `Content-Range`, `Accept-Ranges`, `Location`, `Date`), caching (`Cache-Control`,
  `ETag`, `Last-Modified`, `Expires`, `Pragma`, `Age`, `Vary`, `Cache-Status`, `Cache-Tag`, `CDN-*`,
  `Surrogate-*`), `Set-Cookie`, `Clear-Site-Data`, `Strict-Transport-Security`, `Alt-Svc`, connection
  headers (`Connection`, `Upgrade`, `Proxy-*`, …) and `X-Jkbase-*`.
- **Limits** per site: 64 headers, 32 paths, 8 KiB in all; 1024 headers and paths, 64 KiB, over all
  sites of a project. Values are plain ASCII on one line.

> A browser keeps a file with a fingerprinted name (`app-3f9c2b1a.js`) for a year, together with the
> headers it came with. If you add headers such as `Cross-Origin-Embedder-Policy` to a site people
> already use, make sure its worker scripts get new names in that deploy: a cached copy without the
> header won't start as a worker.

### Built sites (Rust/WASM via Trunk)

A site can be **built server-side** instead of committed — point `build = "trunk"` at a Rust/WASM
frontend and the platform runs the build for you (no local toolchain):

```toml
[sites.app]
source  = "plotweb-web"   # a trunk frontend crate
context = "."             # monorepo: mount a wider tree so sibling path-deps resolve
build   = "trunk"
spa     = true
```

---

## Servers

A server runs inside your project's microVM with its own port and optional persistent storage. By
default the platform **builds it from source** — push raw code, the language is auto-detected, and
the build happens server-side in a throwaway microVM:

```toml
[servers.api]
source = "./server"           # build subdir (default ".")
# context = "."               # monorepo: mount a WIDER tree so sibling path-deps resolve (default = source)
# language = "bun"            # optional hint; auto-detected (bun|node|rust|python|go)
port = 8080                   # REQUIRED — authoritative for routing (no default; omitting it fails the deploy)
# command = ["/opt/bun/bin/bun", "run", "start"]   # optional: override the launch argv (argv[0] absolute)
health_check = { path = "/health", interval = "10s", timeout = "5s" }
volumes = [{ name = "data", mount = "/app/data" }]

[routes]
"/api/*" = { service = "server", name = "api" }
```

Then send it some traffic with a `[routes]` entry (see [Routing](#routing--custom-domains)). A
server named `api` is reached by whatever paths/hosts you route to it.

> A server receives **only** the paths a `[routes]` entry sends it — nothing is routed by default,
> even in a project with no `[hosting]`/`[sites.*]`. Without a route every request falls through to
> the (empty) static server and answers `404 Not Found`. To send every path to one server:
>
> ```toml
> [routes]
> "/" = { service = "server", name = "web" }
> ```
>
> Longer route prefixes still win over `"/"`. Static sites share the same rule: the **longer prefix
> wins** between a route and a site, and a tie goes to the route. So a `"/"` route keeps `/` (even
> with a site at `/`), while a site at a longer prefix is served beside it — handy for legacy
> folders that keep their paths next to an app:
>
> ```toml
> [routes]
> "/" = { service = "server", name = "web" }
>
> [sites.games]                # https://<project>.jkbase.app/games/…
> public = "./legacy/games"
> prefix = "/games"
> ```

> Paths under `/_jkbase` are reserved for the platform: from the internet they always answer
> `404 Not Found`, on every host, whatever your routes say. The platform itself still reaches
> them inside your VM — that is how `[mail.inbound] route = "/_jkbase/mail"` gets your mail.

**Bring your own Dockerfile** (the escape hatch). The platform builds it *server-side* with
[buildah](https://buildah.io/) — still no Docker on your machine — and runs the resulting image as
a self-contained server. Omit `language` (the image brings its own runtime — setting both is
rejected); `dockerfile` defaults to `<source>/Dockerfile`; `port` stays authoritative for routing:

```toml
[servers.api]
builder = "dockerfile"
dockerfile = "./Dockerfile"
port = 8080
```

The whole build normally runs inside the 600 s network window. For a longer build, split the
Dockerfile so the steps that download come first, in a named stage, and set `fetch_stage`: that
stage builds online, then the network is sealed and the rest builds offline, up to the project's
build timeout. A later stage that needs the network fails, naming the step; every fetch-stage step
must be reproducible, since the offline phase starts by checking it rebuilds to the same image.

```toml
[servers.api]
builder = "dockerfile"
fetch_stage = "deps"          # FROM rust:1.91 AS deps … RUN cargo fetch --locked
port = 8080
```

With `fetch_stage` set, `ADD <url>` and `ADD <git remote>` are refused in every stage (buildah
downloads them again to check its layer cache, so they can never be reused offline): download with
`RUN curl …` in the fetch stage instead, and `COPY` your own files. A build without `fetch_stage`
runs online and is unaffected. `ONBUILD` instructions inherited from a base image aren't checked,
so a base's `ONBUILD ADD <url>` or `ONBUILD COPY --from=<image>` fails offline in the second phase.

Volumes persist across deploys. Build output does not — that's the point.

**Disk size.** All servers' volumes are folders on one data disk, 1 GiB unless you say how much room they need:

```toml
[volumes]
size = "10GiB"                # same format as [database] size
```

The disk grows at the deploy that raises `size`; what is on it stays. Before you raise it:

- **It counts at its full size against the storage quota** (16 GiB by default), however little is on it. A deploy whose disk
  doesn't fit beside the rest of the project is refused, and your current version keeps running.
- **It can't shrink.** With a smaller `size`, none, or after a rollback the disk stays as large as it is, and keeps counting so.
  A rollback is never refused for its size: a disk that has yet to grow then gets what room there is.
- **There is no limit per volume:** one that fills the disk leaves the others no room. A `colocated` database is on that disk
  too. If `[database]` sets a `size` as well, the disk gets the sum of the two. A `dedicated` database has a disk of its own,
  sized by `[database]` alone, and both disks must fit in the quota.
- **Disk backups copy every block ever written,** those of deleted files included. A disk with more than 27 GB of
  them can't be backed up at present.

**Rust toolchain.** Rust servers and `build = "trunk"` sites build with the compiler your repo pins:
a `rust-toolchain.toml` (or legacy `rust-toolchain`) in the build dir or any parent up to `context`
is honoured, so the builder runs the same toolchain as your dev box and CI:

```toml
# rust-toolchain.toml
[toolchain]
channel = "1.99.0"            # stable | beta | nightly[-YYYY-MM-DD] | a release like "1.99.0"
targets = ["wasm32-unknown-unknown"]
```

It's installed from the official Rust dist server during the build's network-up fetch phase and
cached per project (the first build on a new version downloads it once). `channel`, `targets` and
`components` are honoured (the `minimal` profile is always used); a custom `path` toolchain is
refused, as is anything older than Rust 1.70. A `-x86_64-unknown-linux-gnu` host suffix is
accepted. With no pin, the builder's baked toolchain is used. A floating channel (`stable`, `beta`,
`nightly`) resolves at build time, but a new upstream release alone doesn't trigger a rebuild:
unchanged source is reused as-is. Pin an exact release for reproducible builds.

**Native dependencies.** The Rust server builder carries a C toolchain (gcc, make), `pkg-config`,
CMake 4, the OpenSSL 3 headers and git, so `-sys` crates that compile C with `cc`, find OpenSSL
through pkg-config, or drive CMake (such as `aws-lc-sys`, behind `aws-lc-rs`) build as they do on
your machine. A server that dynamically links a library from the builder (openssl, say) gets
that library shipped with its build. Rust functions and
`build = "trunk"` sites have the same C toolchain and CMake for their build scripts. There's no
per-app system package list: a crate that needs another system library needs a Dockerfile (see
**Bring your own Dockerfile** above). A crate with a pre-3.5 `CMakeLists.txt` fails on CMake 4 as
it does anywhere; set `CMAKE_POLICY_VERSION_MINIMUM = "3.5"` in its `.cargo/config.toml` `[env]`.

### Monorepos & workspaces

By default a target is built from **just its `source` subdir** — that subdir is all that's mounted
in the build VM. So a crate or package that depends on an **in-repo sibling** by relative path
fails to build, because the sibling lives outside the mount.

Add an optional **`context`** — the directory mounted as the build root, exactly like a **Docker
build context**. `source` is then the working directory *within* it:

```toml
[servers.api]
source  = "crates/api"   # WHERE the build runs (the app dir)
context = "."            # WHAT is mounted as the build root (the whole workspace)
port    = 8080
```

Now the whole workspace is mounted, so `../common` resolves. This is buildpack-agnostic — it works
the same for Rust workspaces, pnpm/yarn/npm workspaces, Go multi-module repos, Python monorepos,
and `build = "trunk"` sites.

Rules: `context` defaults to `source`, so **omitting it changes nothing**. `source` must live
**inside** `context`, and both must be relative paths inside the project (no `..`/absolute). Keep
`context` no wider than the path-deps require — a wide context mounts more of your repo into the
build (bigger build, weaker reproducibility), so prefer `apps/` over `.` when that's enough.

### Build memory

Each target builds in its own VM with **4 GiB of RAM** by default. A build that needs more is
OOM-killed inside that VM, and the deploy says so — `build ran out of memory: the 4096 MiB build VM
OOM-killed 1 process` — rather than failing with a bare exit status. Fat LTO, `codegen-units = 1`
and several large wasm crates linking at once are the usual culprits; trim those, or ask the
platform operator to raise the project's build memory.

### Only what changed gets rebuilt

Each target is keyed by exactly what goes into it: the tree mounted in its build VM, its
build-affecting settings, and the toolchain image. Deploy again and a target whose key is unchanged
**reuses the artifact its last build produced** — no build VM, no build-minutes. The CLI marks it:

```
  [server] api — succeeded (reused — inputs unchanged)
  [static] app — succeeded
```

On a wide `context` that means unrelated edits still rebuild — your marketing site, your docs,
your `jkbase.toml` — because they're inside the mounted tree. Name them with **`exclude`**: globs
relative to the context, Docker-context style (`*` stays inside one path segment, `**` crosses
them). A deploy tells you which paths are worth excluding.

```toml
[servers.api]
source  = "crates/api"
context = "."
exclude = ["site", "docs", "*.md", "jkbase.toml"]   # not mounted, not part of the key
port    = 8080
```

Excluded paths leave the build mount *and* the key together, so a reuse can never be stale — but
they really are gone from the build, so exclude only what this target doesn't use. (Careful with a
server that serves files from its own tree: on the Bun/Node buildpacks the app layer is the whole
context, so excluding a directory your server reads at runtime makes it 404 in production.)

Nothing is excluded for you. `jkbase deploy --rebuild` builds every target from scratch, and a
cached artifact is never reused for longer than a week — so an unpinned dependency or a Dockerfile
`FROM` still gets re-resolved regularly.

---

## Functions (WASI components)

Write a function in **Rust or JavaScript/TypeScript**; the platform builds it server-side (no local
toolchain) to a single **`wasi:http` component** and runs it in the project's microVM — on request
or on a cron schedule. One component ABI (`wasi:http/incoming-handler`) across every language,
executed via [wasmtime](https://wasmtime.dev/).

```toml
[functions.hello]
source   = "./functions/hello"   # source dir; built to a wasi:http component server-side
language = "rust"                # rust | javascript (auto-detected from the source if omitted)
# schedule = "*/5 * * * *"       # optional: also (or instead) run it on a 5-field cron
# egress   = ["api.stripe.com"]  # optional: enforce an outbound allowlist (see below)

# Reach it at /functions/hello, or route it explicitly:
[routes]
"/hello/*" = { service = "function", name = "hello" }
```

A Rust function exports a handler via the `wasi` crate's `proxy::export!`; a JS function is a
Service-Worker-style `addEventListener('fetch', …)` handler (ComponentizeJS / StarlingMonkey). See
`templates/function-rust` and `templates/function-js`. (Only **Rust** and **JavaScript/TypeScript**
build today.)

**What functions can do:** handle HTTP, compute, run on a schedule, read their project's
**secrets** (Rust via `std::env`, JS via `process.env`), make **outbound HTTP** with `fetch`, and
read/write their project's **own object store**. Each invocation is sandboxed and bounded (epoch +
30s wall-clock + 128 MiB memory; 10 MiB request/response bodies) and runs fresh — no state persists
between calls. A scheduled invocation arrives as a plain `POST /functions/<name>` with header
`x-jkbase-trigger: schedule`. Function routes are request/response only (a WebSocket/upgrade request
gets `426 Upgrade Required`).

### Outbound network & object store

Both are **host-mediated and default-deny SSRF-guarded** — the guest owns no kernel sockets; every
outbound request goes through one vetted door that pins DNS and IPs and refuses the platform's own
addresses, all private/metadata ranges, and IPv6, and never follows redirects.

**Public egress** is policed **per function** by `egress` in `jkbase.toml`:

| `egress =` | Behaviour |
|---|---|
| *(omitted)* | **Default** — public egress allowed and observed/metered. |
| `["api.stripe.com", "api.twilio.com"]` | **Allowlist** — only these exact hosts. |
| `false` | **Sandbox** — deny all public egress. |

Set a project-wide **ceiling** with `[hosting] function_egress = …` (same three shapes); a function
may narrow it but never widen past it. (`egress = []` / `function_egress = []` are rejected — use
`false` to sandbox.)

**Object store**: a typed capability (`jkbase:objectstore/store`) gives `get` / `put` / `delete` /
`list` over keys in your project's own `functions` bucket. The credential is minted per deploy and
injected host-side — it never appears in `process.env`, and it keeps working even under
`egress = false`. (Need other buckets? Hold your own [S3 access key](#object-storage-s3-compatible)
as a secret and `fetch` the storage host, subject to your egress policy.)

> The legacy WASI **preview1** path (`_start` + stdin/stdout JSON) still runs unchanged beside the
> component runtime, so older functions keep working; `runtime = "wasip1"` is a supported build path
> for Rust (compute + secrets only — no outbound, no object store).

---

## Managed databases (RhypeDB)

Every project can have its own **managed database** — a [RhypeDB](https://rhypedb.com) instance that
boots inside the project's microVM (or a dedicated sibling VM), backed up automatically, reachable
from your laptop over TLS, and — when you want it — enforcing **default-deny, per-user security
rules** against verified end-user identities. No database to provision, patch, or babysit.

### Turn one on

Add a `[database]` table pointing at a RhypeDB schema file in your source tree:

```toml
[database]
schema = "schema.rhype"    # REQUIRED: your RhypeDB SDL schema
# size   = "4GiB"          # data-disk size (default 1 GiB — bump it for a real workload)
# tier   = "colocated"     # "colocated" (default) or "dedicated"
# rules  = "rules.rhype"   # opt into end-user auth + default-deny rules (see below)
# engine = "rhypedb"       # only value
```

- **`colocated`** (default) runs the database as a second supervised process inside your app's VM —
  zero extra moving parts.
- **`dedicated`** runs it in a **sibling VM** for noisy-neighbor isolation (and the required posture
  before you expose it to untrusted clients). From your app's point of view the two are
  byte-identical.

`size` accepts binary (`GiB`/`MiB`) and decimal (`GB`/`G`) units, case-insensitive. A `colocated` database shares its
disk with your servers' volumes; `[volumes] size` adds room for those ([Servers](#servers)).

### Talk to it from your app

Inside the VM the database is on loopback, open to your own app (which the platform trusts) — no
credentials needed:

- HTTP query plane: `http://127.0.0.1:4200`
- Native wire (what RhypeDB's client uses, including subscriptions): `127.0.0.1:4201`

Point RhypeDB's client — the `@rhypedb/client` package — at `127.0.0.1:4201` (or hit
`POST http://127.0.0.1:4200/query` directly). The database is **loopback-only and never routable**
from the internet.

### Search

Mark a `String` field `@fulltext` and query it with `.matches` — BM25-ranked keyword search with
required terms (`+draft`), phrases (`"due date"`), prefix terms (`camera*`), and an optional English
stemmer (`@fulltext(analyzer: "english")`). The index is kept in step with every write; adding
`@fulltext` to a populated type backfills in the background (`.matches` on that field reports
progress until it's built).

```
type Post {
    title: String @fulltext(analyzer: "english")
}
```
```
Post.matches(.title, "+invoice \"due date\"", k: 20)   # objects in rank order, each with a "score"
```

Vector search (`Vector<N>` fields with `@index`, queried by `.similar`) works with vectors your app
supplies. The managed engine ships without an embedding model, so `@vectorize` (server-side
text-to-vector) isn't available.

### Reach it from your laptop or CI

RhypeDB's native wire is plaintext, so external access rides a TLS edge at `<project>.db.<domain>`
(e.g. `my-app.db.jkbase.app:443`) fronted by a local sidecar. Mint a reach-plane key, then run the
proxy:

```bash
jkbase db key create --label ci        # prints a JKBD… id + a jkbd_… secret (shown ONCE — save it)

export JKBASE_DB_ACCESS_KEY_ID=JKBD0123456789ABCDEF
export JKBASE_DB_SECRET=jkbd_xxxxxxxxxxxx
jkbase db proxy --project my-app       # listens on 127.0.0.1:4200, tunnels to my-app.db.jkbase.app:443
# → point RhypeDB's client at 127.0.0.1:4200 (the sidecar forwards to the DB's native wire — 4201 exists only inside the VM)
```

The tunnel is TLS 1.3, SNI-pinned, verified against public roots; the key authenticates before any
bytes reach the database. `jkbase db key list` / `jkbase db key rm <id>` manage keys. (Prefer the
env vars over `--access-key-id`/`--secret` flags so the secret stays out of your shell history. For
a private/on-prem edge, `--ca-file` *adds* a trust anchor — it's never a skip-verify mode.)

### Backups & restore

Backups run **automatically nightly** and can be taken on demand. The newest 14 are retained (hard
ceiling 45 per project). One that fails is tried again after half an hour, then after pauses that grow to a day:

```bash
jkbase db backup                 # take one now (blocks until complete)
jkbase db backups                # list: id, created, size, status; and how the last restore ended
jkbase db restore <backup_id>    # DESTRUCTIVE overwrite — prompts for the project name (--force to skip),
                                 # then waits and says how it ended
```

The server keeps a checksum of each backup and holds the file against it: weekly, and before every restore, which changes
nothing if the file isn't what was stored. Such a backup is listed as `damaged` and can't be restored; it takes no good one's
place, and is checked once more before it is deleted. One from before checksums were kept is listed as `unchecked`, and can
be restored.

### End-user auth & rules (the Firestore-style path)

By default the managed database is **"for your own trusted backend"** — your server talks to it over
loopback and does its own authorization. To let *end users'* clients touch the data directly, jkbase
gives you two pieces that snap together:

**1. jkbase-Auth — a per-project JWT issuer.** jkbase mints EdDSA (Ed25519) JWTs for your users but
**stores no end-user accounts** — *your* backend authenticates users however it likes, then mints a
per-user token with an issuer key:

```bash
jkbase auth key create --label backend   # prints a jkbk_… issuer key (shown ONCE)
```

Your backend presents that `jkbk_…` key to the issuer to mint a short-lived per-user token:

```http
POST https://auth.jkbase.app/v1/projects/<project-id>/token   # Bearer jkbk_… → a per-user EdDSA JWT
GET  https://auth.jkbase.app/v1/projects/<project-id>/.well-known/jwks.json   # public JWKS (anonymous)
```

Your `<project-id>` (distinct from the project name) is printed by `jkbase project create` and
`jkbase project list`.

`jkbase auth mint --sub <user> --key jkbk_…` does the same from the CLI for local development.
`jkbase auth rotate [--hard]`, `jkbase auth signing-keys`, and `jkbase auth jwks` manage the signing
key (soft rotation keeps the old key in the JWKS for ~24h; `--hard` revokes it immediately).

**2. Rules — default-deny, relationship-aware authorization.** Add `rules` to `[database]`:

```toml
[database]
schema = "schema.rhype"
rules  = "rules.rhype"     # verified end-user principal + default-deny rules
tier   = "dedicated"       # recommended before untrusted clients
```

With `rules` set, jkbase bakes the project's public JWKS into the database VM at deploy, and RhypeDB
verifies each end user's JWT **offline** and enforces your rules against the verified principal —
Firestore-style. Without `rules`, there's no end-user enforcement (the trusted-backend model above).

> **v1 caveat:** the JWKS is baked at deploy, so after a `jkbase auth rotate` you must **redeploy**
> for the database VM to pick up the new key.

You can also browse tables, run queries, edit the schema, and manage keys/backups from the
[web console](#web-console)'s **Database studio** — no sidecar required.

---

## Raw UDP services

Not everything is HTTP. jkbase can expose a **raw UDP port** straight to your app — game servers,
voice servers (TeamSpeak, Mumble), or any custom binary protocol — with the same **scale-to-zero**
story as everything else: an idle service hibernates to nothing, and the **first incoming datagram
wakes it** (~125ms) before being delivered.

Declare an `[l4.<name>]` table. You choose the protocol and the **loopback** port your service binds
inside the VM; the platform allocates the public port:

```toml
[l4.voice]
proto      = "udp"       # REQUIRED ("tcp" is not served yet — UDP only)
guest_port = 9987        # REQUIRED: your service binds 127.0.0.1:9987 (loopback ONLY)
# idle_timeout = 60      # seconds of silence before scale-to-zero (clamped 15–600)
# amp_k = 0             # anti-reflection clamp: 0=off (default); 1..=3 opts in (reply ≤ k× the client's bytes)
```

Deploy, then discover the **platform-assigned public port** (there's no way to know it beforehand):

```bash
jkbase deploy
jkbase l4 ls
# NAME    PROTO  PUBLIC   GUEST    PINNED
# voice   udp    24817    9987
# → clients connect to  <your-host-ip>:24817  (UDP)
```

Things to know:

- **No subdomain routing.** UDP has no `Host`/SNI — clients connect to the **raw host IP + the
  allocated port**, not `*.jkbase.app`. The public port is **sticky** across redeploys and rollbacks.
- Your service **must bind `127.0.0.1:<guest_port>` only** (never `0.0.0.0`/`eth0`) — the only path
  in is the platform's authenticated forward.
- Up to **5** L4 ports per project.
- The public port is auto-allocated from **20000–30000**. A platform operator can pin a fixed port
  (e.g. `9987` so existing client bookmarks keep working) with `jkbase l4 pin <name> <port>` — an
  admin-only command.
- Self-hosting: your cloud/edge firewall must allow inbound **UDP 20000–30000** (jkbase opens its
  own host firewall, but not your provider's). See [Self-hosting](#remote-production-server).

---

## Object storage (S3-compatible)

Every project gets its own **S3-compatible object store** at `https://storage.<domain>` (e.g.
`storage.jkbase.app`). Auth is AWS **SigV4** with per-project access keys, so the AWS SDKs, `aws s3`,
`rclone`, and friends work out of the box — pointed at your jkbase endpoint with **path-style**
addressing and region **`us-east-1`**. Buckets and objects are isolated to the project that owns the
key; another project's credentials can't see them.

Object keys can be up to **1024 bytes** (the S3 limit); a longer key is refused with S3's
`KeyTooLongError` (400).

### Issue an access key

```bash
jkbase access-key issue --label ci      # prints endpoint + id; secret is shown ONCE — save it
jkbase access-key list                  # ids + labels (secrets never shown)
jkbase access-key rm JKBA...            # revoke
```

### What's supported

- **Buckets** — create, delete (empty), head, list. Names are 3–63 chars, lowercase `[a-z0-9-]`.
- **Objects** — `PUT` / `GET` / `HEAD` / `DELETE`, with MD5 ETags, content-type, last-modified, and
  cache-control.
- **Multipart uploads** — initiate / upload part / complete / abort / list uploads (not their parts), for large objects.
- **Upload forms** — a plain body, or the `aws-chunked` framing that current AWS SDKs and the AWS CLI use by
  default. Of that, all three S3 forms work: unsigned with a trailing checksum, and signed chunks with or
  without one. The checksum (CRC32, CRC32C, CRC64NVME, SHA-1 or SHA-256) and every chunk's signature are
  verified, and an upload that is incomplete or doesn't match is refused and nothing is stored. Signed
  chunks need an `Authorization` header, so they don't work with a presigned URL. The other
  `STREAMING-…` forms (SigV4A, for one) and other trailing checksums get `501 NotImplemented`. A large
  upload sent in chunks of only a few bytes each is refused.
- **Create-only writes** — `If-None-Match: *` on a `PUT` or on completing a multipart upload stores the
  object only if nothing has its name, and answers `412 PreconditionFailed` if something does. Of several
  writers at once, one succeeds. Any other condition on a write (`If-Match`, an ETag in `If-None-Match`,
  the `x-amz-if-match-*` headers, also in a presigned URL) is refused with `501 NotImplemented`, never ignored.
  A presigned URL can't enforce create-only: whoever has it chooses whether to send the header.
- **Server-side copy** — `CopyObject` and `UploadPartCopy` (`PUT` with `x-amz-copy-source`) within the
  project, up to 5 GiB per copy or part, so `aws s3 mv` and other tools can rename. With the source conditions
  (`x-amz-copy-source-if-*`), `x-amz-metadata-directive`, and `x-amz-copy-source-range` on a part. The copy counts
  towards the storage quota like an upload, and copying a `STANDARD_IA` object counts as reading it. The answer
  comes once the copy is stored, so **success always means the copy is there**; copy large objects in parts, as
  SDKs do, if your client doesn't wait long. A project runs 4 copies at a time; more wait up to 20 seconds, then get
  `503 SlowDown`. A copy can't be made with a presigned URL.
- **Not supported: tags, ACLs, versions and other S3 sub-resources.** `?tagging`, `?acl`, `?versionId=` and
  the like get `501 NotImplemented`; only reading an object's tags answers, with none. A write or a delete is refused for any query parameter we don't know,
  also one of your own in a presigned URL.
- **Presigned URLs** — time-limited GET/PUT links, no SDK on the client.
- **Listing** — `ListObjects` v1 + v2 with prefix, **delimiter** (folder-style common-prefix
  folding), and pagination (continuation tokens / markers); `max_keys` clamps to 1000.
- **CORS** — per-bucket CORS config (S3 `?cors` subresource) so browsers can upload directly.

A jkbase server from before `aws-chunked` was supported stores the framing as part of the file. For
programs that upload to one, turn it off with the environment variables
`AWS_REQUEST_CHECKSUM_CALCULATION=when_required` and `AWS_RESPONSE_CHECKSUM_VALIDATION=when_required`,
or `request_checksum_calculation = when_required` in the AWS config file.

Per-project quotas apply (defaults: **16 GiB** of storage, **1,000,000** objects, **100** buckets)
and stored bytes count toward the project's storage cap and metering alongside deployments and data
disks. Object-store traffic is served straight off the platform — no extra service to stand up.

Downloads from the `storage.` host are counted per project and shown by `jkbase usage` and in the console,
on a line of their own beside the bandwidth. The figure is **only shown**: it doesn't count towards the
monthly bandwidth limit yet, and no download is refused because of it. It has the headers and content
sent in answer to a `GET` or `HEAD` with a valid key or signed link (listings and errors such as a 404 too, but not
the platform's own 5xx errors), and of a download that breaks off, the part that was sent. Downloads during your builds are in it. Uploads aren't, nor are
downloads by an app running on the platform, yours or another's: those are in that app's VM traffic already.

### SDKs

A zero-dependency SigV4 client (Web Crypto + `fetch`; Node 18+, Deno, browsers) lives in
[`sdk/js`](sdk/js) as `@jkbase/objectstore` (vendor it from this repo — not yet on npm) — a minimal
subset (create bucket, put/get/delete, list, presigned GET):

```js
import { ObjectClient } from "@jkbase/objectstore";

const s3 = new ObjectClient("https://storage.jkbase.app", accessKeyId, secretAccessKey);
await s3.createBucket("uploads");
await s3.putObject("uploads", "hello.txt", "hi", "text/plain");
const bytes = await s3.getObject("uploads", "hello.txt");   // Uint8Array
const url   = await s3.presignedGet("uploads", "hello.txt", 900); // 15-min link
```

A fuller **Rust** client — buckets, streaming objects, multipart, presigned GET/PUT, paged listing,
typed errors — lives in [`sdk/rust`](sdk/rust) as `jkbase-objectstore-client` (consume it as a
path/git dependency — not yet on crates.io):

```rust
use jkbase_objectstore_client::ObjectClient;

let s3 = ObjectClient::new("https://storage.jkbase.app", access_key, secret);
s3.create_bucket("assets").await?;
s3.put_object("assets", "hello.txt", b"hi".to_vec(), "text/plain").await?;
let body = s3.get_object_bytes("assets", "hello.txt").await?;
```

Both speak the same SigV4 canonicalization the server verifies — no AWS SDK bloat. (Any AWS SDK also
works: set path-style addressing and region `us-east-1`.)

### Public files

Objects are private unless you say otherwise. Name a bucket, or prefixes in it, in `jkbase.toml`, and from the
next deploy anyone can download them, without a key and without waking your app:

```toml
[storage.public]
assets = ["game/", "img/"]    # just these prefixes; [""] is the whole bucket

[storage.private]
assets = ["game/drafts/"]     # a private hole in a public prefix
```

```
https://<project>.files.jkbase.app/assets/game/level-1.pak
```

(If the platform's operator has switched this address on.)

- **`GET` and `HEAD` of one file.** No listing, no query strings. Anything not public answers the same 404 as a
  file that doesn't exist. Slow-tier objects are never public.
- **Paths are taken as written.** Encode spaces and other special characters as usual. A key with a `.` or `..`
  segment, `//`, `\`, `%` or a control character has no public address: the request gets 400.
- **Resuming works:** `Range` with `If-Range` and the `ETag`, and `If-None-Match` for a 304.
- **Any site may load them** (`Access-Control-Allow-Origin: *`), including one that needs
  cross-origin isolation. They are data, not pages: every answer has `Content-Security-Policy: sandbox`, so an HTML or SVG
  file runs no scripts here. Put pages on your site.
- **Caching is up to you.** An object's own `Cache-Control` is sent along; without one it is `public, max-age=60`.
  A file you overwrite or make private stays in browsers for that long. For files whose name changes with their
  content, upload with `public, max-age=31536000, immutable`.
- **Making files private again** takes a deploy. New requests are refused at once, and running downloads end
  within seconds. Deleting a file does the same without one. Overwriting a file lets running downloads finish with
  the old version.
- **It counts towards your bandwidth.** Over the monthly cap, downloads end and requests get 402. Per project:
  500 requests a second (429 past that) and up to 1024 downloads at once (503), fewer when the server is busy.
  Anyone can use these up, so **an installer must retry 429 and 503** after the seconds in `Retry-After`, and resume
  what breaks off: a restart of the server ends downloads, and so may a very slow connection when all places are taken.
- **Before a launch,** make sure the cap fits (100 GiB is about 48 installs of 2.1 GiB), and download each file once
  so that it is in memory.

### Slow storage tier

Cheap storage for files you rarely read: usually a fraction of a second slower to the first byte,
then normal speed. No restore request, no waiting.

**It is off until the platform operator turns it on for your project** (a slow budget of 0 means
off). Ask the operator for a budget; until then a slow upload is refused with `InvalidStorageClass`.

**Put files there** with the standard S3 header, so existing S3 tools work:

```bash
aws s3 cp big.tar s3://archive/big.tar --storage-class STANDARD_IA \
  --endpoint-url https://storage.jkbase.app      # sends x-amz-storage-class: STANDARD_IA
```

or make whole prefixes slow in `jkbase.toml`, applied at the next deploy (new writes only; a prefix
written slow stays slow even if the upload says `STANDARD`):

```toml
[storage.slow]
archive = [""]                # the whole bucket ("" must be written explicitly)
assets  = ["raw/", "old/"]    # just these prefixes
```

**Price:** $12 per TB-month stored, $10 per TB read, where a TB is 10^12 bytes. Every slow object
is billed for at least 30 days from its write: deleting or overwriting it sooner still bills (and
counts against your budget) until day 30. Reads count the bytes fetched from the provider, in whole
64 KiB chunks, so a small ranged read costs a little more than its length.

**Limits:**

- **Budget** — the slow bytes your account may hold, across all its projects (each project's budget
  adds to the total), including early-deleted bytes still inside their 30 days. Past it, uploads get
  `507 QuotaExceeded`.
- **Read cap** — slow bytes you may read per month; past it, reads get `403 QuotaExceeded` until
  the month resets. A cap of 0 means no slow reads.
- **Private only.** Slow objects are never public and never served by a public host. Read them with
  SigV4 or a presigned link, and **a link to a slow object lasts at most 1 hour** (`X-Amz-Expires`
  over 3600 is refused).

**See where you stand** with `jkbase slow-tier`, or the "Slow storage tier" card on the console's
Storage tab: bytes stored (moved to the slow tier, and not yet moved — those wait on local disk for
the mover and are already billed as slow), files not yet moved, your budget, reads against the cap,
early-delete charges still to come, and this month's estimated cost.

**Moved files are billed twice for a short while.** After a file moves to the slow tier, its local
copy stays on our disk until the remote copy has been read back whole and the next confirmed
backup of the storage index, which is usually nightly, covers the move. Only then is it freed. Until then the file is billed as slow storage and also as standard
storage, because it really does take up disk on both. `jkbase slow-tier` and the console show these
bytes on their own "Awaiting release" line, apart from the slow estimate.

**What we promise:** encrypted with a per-project key, and **one copy**, at OVH in Virginia. Once a
file's local copy is freed, losing the provider copy loses the file. Deleting is final, and the slow
tier is not a backup of itself.

### Backups off the server

Where the operator has turned them on, the server sends encrypted copies of what a project stores to
another provider. `jkbase backup` tells you, as the project's owner, how that stands:

```bash
jkbase backup                 # last copies and what they lack, what waits and why, the limit used
jkbase backup --files         # the files not sent yet as they are now, a page at a time
jkbase backup --json          # the server's answer as JSON (also with --files)
```

- **It covers your object store, your managed database and your mailboxes.** Servers' data disks are not
  copied off the server unless you turn that on. Mailboxes are copied once a day, always and at no charge:
  if the server's disk is lost, so is all mail since the last copy, normally up to a day's. It says when that copy was made and what
  would be lost now: more if the copies are late or off, everything before the first. Apart from that it says
  which copy was checked and what was read in it. A copy not checked yet may turn out to be unreadable. **Mailboxes with more than
  about 27 GB in use on their disk aren't copied:** the server can't read more in the time a copy has. It then says TOO BIG, and an earlier copy is kept.
  Slow-tier files are off it already, but kept in that one place only.
- **It says OFF when the server sends no backups.** `jkbase db backup` is separate: those copies stay
  on the server.
- **There is a limit, for all your projects together.** Copies of files you overwrite or delete count
  until they expire. When the next file doesn't fit, it and those after it wait until older copies expire.
- **A file the server can't read from its own disk as it was stored is said to be so,** and holds up no other. No backup
  has it as it is now. The server keeps trying; uploading the file again replaces it.
- **A file is backed up once it was sent and a later copy names it.** A restore brings your files
  back as the last good copy has them. `jkbase backup` says whether that is how they are now.

---

## Routing & custom domains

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

### Wildcard domains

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
  the platform's ACME DNS-01 backend (see [Self-hosting](#self-hosting-jkbase)); the delegation zone
  defaults to `_acme-delegation.<domain>` (`ACME_DELEGATION_ZONE` to change it — it must sit under
  `--domain`, in the zone the DNS-01 backend writes).

Design and threat notes: [`docs/wildcard-domains.md`](docs/wildcard-domains.md).

---

## Managing secrets

```bash
jkbase secret set STRIPE_KEY=sk_live_...
jkbase secret list
jkbase secret rm STRIPE_KEY
```

Secrets are scoped to the project from your `jkbase.toml` (or pass `--project`). They're injected
into your server's environment and **never** touch the on-disk deployment artifact — they live only
in the per-VM metadata image. Reserved vars (`PORT`/`HOME`/`HOSTNAME`/`PATH`) can't be clobbered by a
secret, no matter how creatively you name it.

A change applies on your next `jkbase deploy` — or, without a rebuild, with **`jkbase restart`**,
which re-injects current secrets/env and restarts the server in place:

```bash
jkbase secret set STRIPE_KEY=sk_live_...
jkbase restart                 # apply it now, no rebuild (deploy rebuilds from source)
```

---

## Deploying

Three ways to get code live, all first-class:

**1. From your machine.** The primary path:

```bash
jkbase deploy
```

**2. Push-to-deploy over git.** `connect` only mints a token and adds a local `jkbase` remote (it
touches `.git/config`, nothing tracked); a push to `main` builds and deploys. One that arrives during
another build, a restart or a rollback is built and deployed right after it:

```bash
jkbase repo connect          # mint a push token + add the local `jkbase` remote
git push jkbase main         # build + deploy
```

**3. GitHub Actions.** Opt into a workflow explicitly (it writes a *tracked* file, so it's never a
surprise side effect):

```bash
jkbase repo github           # scaffold .github/workflows/jkbase-deploy.yml — then commit it
#   set the token from `repo connect` as the JKBASE_GIT_TOKEN repo secret, and
#   every push to main/master deploys via Actions.

jkbase repo token            # re-mint the token (revokes the old one)
jkbase repo disconnect       # revoke the token + remove the remote
```

### Leaving files out of a deploy

`node_modules`, `.git` and `target` are never uploaded. List anything else under `[project]`:

```toml
[project]
name   = "my-app"
ignore = [".env*", "data", "**/*.log", "public/drafts"]
```

Globs are relative to the project root, in the same dialect as `exclude` (`*` stays inside one path
segment, `**` crosses them, so `*.log` is top-level only and `**/*.log` is everywhere). A matching
directory drops its whole subtree. Ignored paths never leave your machine on `jkbase deploy`, and the
platform drops them again when it receives the source, so a git push gets the same result. They're
never served by a site, never mounted in a build, and never part of a build key. `jkbase.toml` itself
is always kept. Your `.gitignore` isn't consulted: a deploy may need a locally built `dist/` that git
ignores.

`ignore` is for the whole deployment. A target's `exclude` only trims what that one build sees.

---

## Web console

The platform ships a browser console (itself a jkbase-hosted static site) at `https://console.<domain>`.
Sign in with your token to manage projects without the CLI: deployments and rollback, live logs,
secrets, custom domains, month-to-date usage, S3 access keys, a **storage browser** (upload,
download, delete, folder-style listing), and a **Database studio** for the managed database (browse
tables, run queries, view/edit schema, manage reach-plane keys, take/restore backups). The console
talks to the object store and database over session-scoped Bearer APIs — your S3 secret and database
credentials never touch the browser.

---

## `jkbase.toml` reference

Everything lives in `jkbase.toml`. The kitchen sink, with every table:

```toml
# Top-level bare keys MUST precede any [table] header.
domains = ["example.com", "www.example.com"]   # custom-domain aliases for the whole project

[project]
name = "my-app"
# ignore = [".env*", "data"]   # never uploaded, served, or built (globs from the project root)

# --- Static site (shortcut) ----------------------------------------------
[hosting]
public = "./dist"
spa    = true
# function_egress = ["api.stripe.com"]   # project-default egress CEILING for functions

# --- Multi-site hosting (each can claim a subdomain / custom domain) ------
[sites.docs]
public = "./docs/build"
prefix = "/docs"
# domain = "docs"                # -> docs.jkbase.app (or a full "docs.example.com")
# [sites.docs.headers]           # response headers for this site ([hosting.headers] without [sites.*])
# "X-Frame-Options" = "DENY"
# [sites.docs.headers."/embed/*"]   # ... and for a path within it; the most specific wins
# "X-Frame-Options" = "SAMEORIGIN"

[sites.app]                      # a BUILT site (Rust/WASM via trunk)
source  = "plotweb-web"
context = "."
build   = "trunk"
spa     = true

# --- A source-built server (Bun/Node/Rust/Python/Go) ----------------------
[servers.api]
source       = "crates/api"      # build subdir (default ".")
context      = "."               # monorepo: mount a wider tree; source must be INSIDE context
# exclude    = ["docs", "*.md"]  # globs left OUT of the build input (and so out of its build key)
# language   = "rust"            # optional hint (bun|node|rust|python|go); auto-detected
port         = 8080              # REQUIRED — authoritative for routing (no default)
# command    = ["/opt/bun/bin/bun", "run", "start"]   # optional argv override; argv[0] absolute
health_check = { path = "/health", interval = "10s", timeout = "5s" }
volumes      = [{ name = "data", mount = "/app/data" }]

# --- Room for all servers' volumes (one shared data disk) -----------------
# [volumes]
# size = "10GiB"                 # default 1 GiB; counts in full against the storage quota, never shrinks

# --- A Dockerfile server (escape hatch) -----------------------------------
[servers.legacy]
builder    = "dockerfile"
dockerfile = "./Dockerfile"      # defaults to <source>/Dockerfile
# fetch_stage = "deps"           # two-phase: only this stage builds online, the rest offline
port       = 3000                # do NOT set `language` here (mutually exclusive)

# --- A WASI function (HTTP and/or cron) -----------------------------------
[functions.hello]
source   = "./functions/hello"
# language = "rust"              # rust | javascript; auto-detected
# runtime  = "wasi-http"         # default; "wasip1" = legacy Rust path
# schedule = "*/5 * * * *"       # optional cron
# egress   = false               # false=sandbox | (omit)=default+observe | ["api.stripe.com"]=allowlist

# --- Managed database (RhypeDB) -------------------------------------------
[database]
schema = "schema.rhype"          # REQUIRED
# rules  = "rules.rhype"         # opt into verified end-user auth + default-deny rules
# size   = "4GiB"                # data-disk size (default 1 GiB)
# tier   = "colocated"           # or "dedicated" (sibling VM)
# engine = "rhypedb"             # only value

# --- Raw UDP ingress (e.g. a voice server) --------------------------------
[l4.voice]
proto        = "udp"             # REQUIRED ("tcp" not yet supported)
guest_port   = 9987              # REQUIRED — the loopback port your service binds
# idle_timeout = 60              # seconds, clamped [15, 600]
# amp_k        = 0               # 0=off (default); 1..=3 opts into the reflection clamp

# --- Connected-repo push build (optional) ---------------------------------
# [build.repo]
# url    = "https://github.com/you/my-app"
# branch = "main"                # default

# --- Explicit routing to servers/functions --------------------------------
[routes]
"/api/*"  = { service = "server",   name = "api" }
"/hello"  = { service = "function", name = "hello" }
```

> The name `rhypedb` is **reserved** for the managed database — a `[servers.*]`/`[functions.*]`/
> `[sites.*]` or a route target named `rhypedb` is rejected at deploy.

---

## CLI reference

| Command | What it does |
|---|---|
| `jkbase init <email>` | Initialize a platform + create the first admin account |
| `jkbase login --token <tok>` | Authenticate with an existing token (or pipe on stdin) |
| `jkbase token replace` | Replace the token you are signed in with; only that one stops working |
| `jkbase token new` | Make one more token, for another device or CI |
| `jkbase project create <name>` | Create a project |
| `jkbase project list` | List your projects |
| `jkbase project info <name>` | Show a project's details |
| `jkbase project delete <name> [--delete-mailboxes]` | Delete a project (and purge its data + secrets). One that has mailboxes asks for its name first, or takes the flag |
| `jkbase deploy [--json]` | Build + deploy the current project |
| `jkbase restart [--force] [--json]` | Restart the server, re-injecting secrets, **without** a rebuild |
| `jkbase rollback [--version N] [--force]` | Roll back to a previous deployment |
| `jkbase deployments` | Show deployment history |
| `jkbase logs [-f] [--service X] [-n N] [--json]` | Tail server logs (`-f` to follow) |
| `jkbase usage` | Month-to-date metered usage (CPU, bandwidth, storage downloads, storage, build-minutes), and your account's projects against its limit |
| `jkbase account` | The account you are signed in to: email, id, and projects against its limit |
| `jkbase slow-tier` | Slow storage tier: stored (and not yet moved), budget, reads, estimated cost |
| `jkbase backup [--files [--after V] [--limit N]] [--json]` | Backups off the server: last copies and whether they have every file as it is now, files not sent yet and why, and share of the account's limit used |
| `jkbase quota [--set-storage-gib N] [--set-bandwidth-gib N] [--set-build-minutes N]` | Show / restrict per-project quotas |
| `jkbase secret set\|list\|rm` | Manage secrets |
| `jkbase access-key issue\|list\|rm` | Manage S3 object-store access keys |
| `jkbase db key create\|list\|rm` | Manage managed-database reach-plane access keys |
| `jkbase db proxy` | Local sidecar tunneling RhypeDB's client to the managed DB over TLS |
| `jkbase db backup\|backups\|restore <id>` | Take / list / restore managed-database backups |
| `jkbase auth key create\|list\|rm` | Manage jkbase-Auth issuer keys (`jkbk_…`) |
| `jkbase auth rotate\|signing-keys\|jwks\|mint` | Rotate the signing key; inspect keys/JWKS; mint a token (dev) |
| `jkbase domain add\|verify\|list\|rm` | Manage custom and [wildcard](#wildcard-domains) domains (`add --site <name>` to bind to one site) |
| `jkbase l4 ls` | List a project's allocated raw-UDP ports (discover the public port) |
| `jkbase repo connect\|github\|token\|disconnect` | Push-to-deploy: mint token/remote, scaffold CI, rotate, revoke |

Every command that hits the control API takes `--api URL` (default `https://api.jkbase.app`), placed
after the subcommand; the token can also come from `$JKBASE_TOKEN`. (`jkbase auth jwks`/`mint` use
`--issuer` instead, default `https://auth.jkbase.app`.) Platform operators have two more:
`jkbase l4 pin <name> <port>` and raising quotas above defaults via `--admin-token`
(`$JKBASE_ADMIN_TOKEN`) — both no-ops on a server started without an admin token. Every project gets
**1000 build-minutes** a month by default (wall clock per build VM, one VM per target); a project
owner's `jkbase quota --set-build-minutes N` can lower its own cap or raise it to the default; where an
operator granted more, the owner can't go past that grant, and lowering it below the default gives the
grant up. With the admin
token, `jkbase quota --set-build-mem-mib N` sizes a project's build VMs (1024–32768 MiB; `0` returns
it to the server default). `--set-build-timeout SECS` gives its build VMs longer to run
(1800–3600 s; default 1800, which is 30 minutes) and `--set-build-vcpus N` more CPUs (1–16;
default 4); `0` clears either. `--set-files-requests-per-sec N` (default 500) and
`--set-files-downloads N` (default 1024) are the operator's too: a project's limits at the public files
address (`docs/files-address.md`). The timeout only lengthens the offline compile: the network window
before the seal stays a fixed 600 s for every project. Tenants can't set any of these. A longer
timeout holds its memory longer: the build next in line may wait for a running one to end, about
30 minutes behind default builds and 60 behind a project granted more. Every build VM on the host
reserves its memory (guest RAM plus VMM headroom) from one shared budget (`jkbase-server --build-mem-budget-mib`, default 18432 — four
default VMs); vCPUs are not budgeted. Waiting builds are admitted fairly across tenants — the tenant
holding the least goes first, so one account's backlog never stalls another's — and a build that
can't get memory within 2 hours (twice the longest build-VM timeout) fails as "capacity busy", so a
bigger VM queues instead of overcommitting the box. Once a deploy's build is admitted,
`jkbase deploy` polls for the project's build timeout plus 5 minutes. (CLI 0.2.1 and older stop
waiting after 12 minutes and say the build did not finish; it carries on, and goes live if it
succeeds.)

**Accounts.** An account may have **20 projects** by default. Every project counts: running, asleep,
never deployed, or still being deleted. An account at or over its limit can't create another; the
projects it has keep deploying, restarting and waking. With the admin token,
`jkbase account --id ACCOUNT --set-max-projects N` raises or lowers it (the owner finds the id with
`jkbase account`). New accounts are limited too: 10 an hour and 20 a day from one address, 30 an hour
and 100 a day on the whole platform. Signing in to an existing account is not affected.

---

## Self-hosting jkbase

So you want to run the whole circus yourself. Respect. jkbase boots real microVMs, so the host needs
**KVM** — a bare-metal Linux box, or a VM/VPS with **nested virtualization** enabled. Today the host
tooling is **Debian/Ubuntu only** (it's all `apt` + a Wolfi/apko image bake; the *images* are
portable, the bake scripts are not).

### Local (development box)

For hacking on jkbase itself, or kicking the tires. `tools/dev` is one idempotent, pin-aware command
that takes a fresh checkout to a working build+runtime box — no more stitching seven scripts together
by hand and wondering which one you forgot.

**You need:** Debian/Ubuntu, a writable `/dev/kvm`, passwordless `sudo`, and `rustup`. (`tools/dev
preflight` checks all of it and tells you what's missing — no guessing.)

```bash
git clone https://github.com/joeleaver/jkbase && cd jkbase

./tools/dev deps        # apt packages + rust targets + adds you to the `kvm` group
#   ↑ log out and back in once so the kvm group membership takes effect

./tools/dev all         # the heavy lifting, all cached + idempotent:
                        #   Firecracker, the 6.12 guest kernel, the language build
                        #   toolchains (bun/node/rust/python/go/dockerfile + the function
                        #   and trunk toolchains), and the shared base layers. Re-run it
                        #   anytime; it only rebuilds what actually changed.

./tools/dev net         # per boot: the build bridge + firewall + cgroup (root)
./tools/dev doctor      # all green? you're good.
./tools/dev test        # optional: the on-box gauntlet — builds a real app in a
                        #   microVM and curls it for an HTTP 200. Proof, not vibes.
```

`tools/dev <stage>` runs any single stage; `--check` is a dry-run that tells you what each stage
*would* do without touching anything. Stages: `preflight deps assets rust kernel toolchains
baselayers net all doctor test`.

To actually **run the platform** locally and deploy to it:

```bash
sudo bash tools/setup-bridge.sh    # the runtime network bridge (jkbr0), once per boot

./target/release/jkbase-server \
  --data-dir   /var/jkbase \
  --fc-dir     .firecracker \
  --agent-bin  target/x86_64-unknown-linux-musl/release/jkbase-agent \
  --build-net \                     # builds fetch deps through the fenced egress proxy
  --build-proxy-any-port 3129       # opt-in: enables `builder = "dockerfile"` builds
                                    #   (`tools/dev net` already opened 3129 in the firewall)

jkbase init you@example.com --api http://127.0.0.1:9090   # bootstrap your local platform
```

Locally there's no wildcard DNS or TLS, so the proxy listens on `:8080` (default `--proxy-port`) and
you reach a deployed site by sending its `Host:` header to `http://127.0.0.1:8080`. The S3 object
store rides along automatically: the server binds it on `127.0.0.1` (`--storage-port`, default 9091)
and the proxy routes `storage.<domain>` to it — no extra process to run.

### Remote (production server)

One command from your workstation provisions a fresh server end to end — system deps, Firecracker, a
release build of jkbase, the **6.12 guest kernel** (built on the box; the layered runtime needs
erofs/overlay), the systemd unit (with socket activation for zero-bounce restarts), and the isolated
build network:

```bash
./tools/provision.sh you@your-server.example.com    # SSH target needs passwordless sudo
```

Then, on the server side (`provision.sh` prints these as it finishes):

1. **DNS creds (wildcard TLS via DNS-01)** — fill in `/var/jkbase/.env`. The wildcard cert is issued
   over ACME DNS-01, so jkbase needs to write a TXT record to your zone. Pick a provider with
   `ACME_DNS_PROVIDER` (default `cloudflare`):
   ```ini
   ACME_EMAIL=you@example.com

   # ACME_DNS_PROVIDER=cloudflare   (default)
   CLOUDFLARE_API_TOKEN_FILE=/var/jkbase/secrets/cloudflare-api-token
   CLOUDFLARE_ZONE_ID=...

   # …or any RFC2136 (dynamic-update) DNS server — BIND/Knot/PowerDNS/etc:
   # ACME_DNS_PROVIDER=rfc2136
   # RFC2136_NAMESERVER=ns1.your-domain.com:53
   # RFC2136_TSIG_NAME=acme-key
   # RFC2136_TSIG_SECRET_FILE=/var/jkbase/secrets/rfc2136-tsig   # holds base64, as in a BIND key file
   # RFC2136_TSIG_ALGORITHM=hmac-sha256    # or hmac-sha384 / hmac-sha512
   # RFC2136_ZONE=your-domain.com          # defaults to --domain
   ```
   Each secret is a file, alone on one line, owned by root and mode 0600; the server refuses to start
   on any other. Paste it in, so it reaches neither the shell's history nor `ps`:
   ```bash
   sudo sh -c 'umask 077 && cat > /var/jkbase/secrets/cloudflare-api-token'   # paste, Enter, Ctrl-D
   ```
   `JKBASE_ADMIN_TOKEN_FILE` gives the platform-operator admin token the same way. The values themselves
   (`CLOUDFLARE_API_TOKEN=` and so on) still work, but never in the unit's `Environment=`: systemd shows
   those to every local user ([docs/server-secret-files.md](docs/server-secret-files.md)).

   With RFC2136, the host must be able to reach the nameserver (UDP/53, the update target), and the
   zone you update must be the one Let's Encrypt resolves publicly. The same backend issues tenant
   [wildcard domains](#wildcard-domains)' certificates by writing TXT records under
   `ACME_DELEGATION_ZONE` (default `_acme-delegation.<domain>`, inside the zone above — no extra
   credentials; the server refuses to start if it isn't inside `RFC2136_ZONE`). Changing it later
   breaks every tenant's existing `_acme-challenge` CNAME, so pick it once.
   `ACME_DIRECTORY_URL` (+ `ACME_CA_ROOT` for its HTTPS root, if not public) points issuance at
   another ACME CA — a private one (step-ca, …) or Pebble for tests; it overrides `--acme-staging`.
   Tenant certificate orders share your ACME account, so they're capped: `TENANT_ACME_ORDERS_PER_3H`
   (default 60, across all tenants — the rest of Let's Encrypt's 300/3 h stays reserved for the
   platform's own certs), of which `TENANT_ACME_RENEWAL_RESERVE_PERCENT` (default 33) only renewals
   may use and any one tenant may take at most `TENANT_ACME_MAX_SHARE_PERCENT` (default 25); plus
   `TENANT_ACME_ORDERS_PER_DAY` (default 20 per tenant, persisted).
2. **Build toolchains** — provisioning bakes only the busybox `default.ext4`. To serve the languages
   above you additionally need the per-language toolchain images (`bun.ext4`, `node.ext4`,
   `rust.ext4`, `python.ext4`, `go.ext4`, `dockerfile.ext4`, plus `jkbuild-function.ext4` for
   functions and `trunk.ext4` for trunk sites) and the shared base layers (base + node + rust +
   rhypedb runtimes). Bake them with `tools/dev toolchains` / `tools/dev baselayers` and drop the
   results in `/var/jkbase/toolchains` and `/var/jkbase/baselayers`. *(Automating this in
   `provision.sh` is on the list.)*
3. **Start it:** `ssh you@your-server 'sudo systemctl start jkbase'`
4. **Point DNS:** `*.your-domain.com → your server's IP`. The wildcard covers each project's
   subdomain plus the reserved hosts `api.`, `storage.`, `console.`, `auth.`, and per-project
   `<project>.db.`.
5. **Open UDP** (only if you use [raw UDP services](#raw-udp-services)) — allow inbound **UDP
   20000–30000** (plus any admin-pinned port) at your cloud/edge firewall. jkbase opens its own host
   firewall, but can't open your provider's.
6. **Bootstrap:** `jkbase init you@example.com --api https://api.your-domain.com`

Ship a code update later with:

```bash
./tools/deploy-server.sh you@your-server.example.com    # pull, rebuild, drain, restart (host + agent)
```

`deploy-server.sh` ships the host binary and agent rootfs but **not** the build toolchain images.
When you change the build pipeline (the `jkbuild` lifecycle) or a toolchain input, rebake the
toolchains in place with:

```bash
./tools/rebake-toolchains.sh you@your-server.example.com   # [LANG …]; default = toolchains already present
```

---

## How it works

A single `jkbase-server` process is the control plane, the reverse proxy, and the orchestrator:

- **Routing & TLS.** The proxy terminates HTTPS (DNS-01 ACME for the wildcard, HTTP-01 for custom
  domains, DNS-01 via CNAME delegation for tenant wildcard domains), maps the request's `Host` to a project, and forwards over a per-VM TAP/bridge. Reserved
  hosts short-circuit that: `api.` (the control API), `storage.` (object store), `auth.` (the
  per-project JWT issuer), and `<project>.db.` (the managed-database TLS reach edge). The console is
  just a normal jkbase project on `console.<domain>`. Raw UDP is routed by port, not `Host`.
- **On-demand boot & hibernation.** Idle projects (default 5 min) hibernate to a snapshot; the next
  request — HTTP *or* the first UDP datagram — wakes them in ~125ms. A project
  over its monthly bandwidth cap is put to sleep whole, a dedicated database's VM included, and
  stays parked until the monthly reset or a raised cap; until then deploys, git pushes (to
  any branch), rollbacks, restarts, and database schema changes, restores, backups and queries are
  refused. The cap counts the traffic of all its VMs
  plus the mail it sent, the bandwidth `jkbase usage` shows; downloads from `storage.` are shown beside
  it and don't count yet.
- **Requests when a VM stops** (deploy, restart, rollback, sleep, delete). A `GET` or `HEAD` that has no
  answer yet goes to the next VM, once; any other request the VM was handed gets a `502`, as the app may
  have acted on it already. Requests that arrive while a deploy, restart or rollback swaps the VM wait up to
  30 seconds for the new one. A `GET` that takes the app longer than the idle timeout runs again after the
  sleep, and gets a `502` if the app falls asleep over it a second time. A response that
  has begun is cut off so that the client sees it is incomplete, and WebSockets close. Going to sleep leaves
  those two open: they go on when the snapshot wakes.
- **Static files without the VM.** Where the operator has switched it on (`/static-edge`, per project or for
  everyone), the proxy answers static requests itself from the live deployment, so a sleeping site needs no
  wake. A page of a project that also has an app wakes it in the background. These bytes count towards the
  bandwidth cap. Anything else, or over the proxy's limits, goes to the VM.
- **Compressed static files.** The files the proxy serves itself go out as Brotli or gzip to browsers that
  accept it: text, scripts, `.wasm`, `.json`, `.svg` and the like, up to 128 MiB each. There is nothing to
  configure: the copies are made in the background after a deploy, and until then the file is sent as it is.
  Bandwidth counts the bytes sent. The live version's copies count as storage, but never stop a deploy or an
  upload: they go when the project needs the room.
- **Per-project microVM.** Each project boots its own kernel under Firecracker + the jailer with a
  content-addressed, layered read-only rootfs (shared Wolfi base + per-language runtime, page-cached
  across tenants) plus a thin app layer. An in-VM `jkbase-agent` mounts the layers, injects secrets,
  supervises servers/functions/the database, and serves the app on port 80.
- **Storage substrate.** Storage is abstracted behind four pluggable roles — control store, lease,
  data disk, and blob store. The single-host defaults are `redb`, file locks, loop devices, and the
  local filesystem; cluster backends (etcd, Ceph RBD, S3-compatible) exist behind feature flags but
  are **not** the production path yet. The platform never assumes S3 for its *own* state — object
  storage is a product it serves, not a dependency it leans on.

### Why microVMs instead of containers?

Because "all tenants are untrusted" is a load-bearing assumption here, not a slogan. A shared kernel
is a shared fate; a hypervisor boundary is not. Every project boots its own kernel under Firecracker
+ the jailer, builds run in sealed VMs with **default-deny egress** (a build can reach pinned package
registries and nothing else — no SSRF into your control plane) and a **fetch-then-seal** model (the
host tears the network down before the offline compile), shared base layers are integrity-checked
with **dm-verity** (a poisoned shared layer can't ride into every tenant), and data disks are fenced
read-write-once so a restored or relocated VM can never scribble on a disk another VM still holds.
It's more moving parts than `docker run`. It's also a lot harder for tenant #2 to ruin tenant #1's
afternoon.

### Status

Single-host is the production configuration today. Static sites, server apps (Bun/Node/Rust/Python/Go
+ Dockerfile), functions (Rust/JS → `wasi:http`, with host-mediated outbound HTTP and own-bucket
object-store access), raw UDP services with scale-to-zero ingress, the **managed database** (RhypeDB
— co-located or dedicated, with a TLS reach-plane, automatic + on-demand backups, a per-project
jkbase-Auth JWT issuer, and default-deny end-user rules), S3-compatible object storage, secrets,
custom domains, metering/quotas, and push-to-deploy are all live and proven on prod. Still to come:
a browser-facing WebSocket gateway for the managed database, a console rules editor, and TCP for raw
L4. The next infrastructure arc is the HA / multi-node cluster layer (the substrate seams are in
place for it).

---

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option — the
standard Rust permissive combo. Use whichever suits you.

Unless you state otherwise, any contribution you intentionally submit for inclusion shall be
dual-licensed as above, with no additional terms.
