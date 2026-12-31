# `jkbase.toml` reference

`jkbase.toml`, at the root of your project, says what to build and serve. A small one:

```toml
[project]
name = "my-app"

[hosting]
public = "./dist"
```

## Everything at once

```toml
# Top-level bare keys MUST come before any [table] header.
domains = ["example.com", "www.example.com"]   # custom domains for the whole project

[project]
name = "my-app"
# ignore = [".env*", "data"]     # never uploaded, served or built (globs from the project root)

# [hosting] is the one-site shortcut. With [sites.*] below only function_egress still applies.
[hosting]
function_egress = ["api.stripe.com"]           # ceiling for all functions

[sites.docs]
public = "./docs/build"
prefix = "/docs"
# domain = "docs"                # → docs.jkbase.app, or a full "docs.example.com"
# [sites.docs.headers]           # response headers for this site
# "X-Frame-Options" = "DENY"
# [sites.docs.headers."/embed/*"]
# "X-Frame-Options" = "SAMEORIGIN"

[sites.app]                      # built on the platform (Rust/WASM via trunk)
source  = "crates/web"
context = "."
build   = "trunk"
spa     = true

[servers.api]
source       = "crates/api"      # build subdir
context      = "."               # monorepo: mount a wider tree; source must be inside it
# exclude    = ["docs", "*.md"]  # left out of the build
# language   = "rust"            # bun | node | rust | python | go; detected if omitted
port         = 8080              # REQUIRED
# command    = ["/app/entrypoint.sh"]    # start command; first item absolute
health_check = { path = "/health", interval = "10s", timeout = "5s" }
volumes      = [{ name = "data", mount = "/app/data" }]

[volumes]
size = "10GiB"                   # room for all volumes

[servers.legacy]                 # your own Dockerfile
builder    = "dockerfile"
dockerfile = "./Dockerfile"
# fetch_stage = "deps"           # only this stage builds online
port       = 3000                # don't set `language` here

[functions.hello]
source     = "./functions/hello"
# language = "rust"              # rust | javascript | typescript
# schedule = "*/5 * * * *"       # cron, UTC
# egress   = false               # false | omitted | ["api.stripe.com"]
# exclude  = ["testdata"]

[database]
schema = "schema.rhype"          # REQUIRED
# rules  = "rules.rhype"
# size   = "4GiB"
# tier   = "colocated"           # or "dedicated"
# engine = "rhypedb"             # the only value

[l4.voice]
proto      = "udp"               # REQUIRED
guest_port = 9987                # REQUIRED
# idle_timeout = 60
# amp_k        = 0

# [mail.inbound]                 # mail into your app (needs mail approval)
# route      = "/_jkbase/mail"
# recipients = ["support", "reply+*"]

# [storage.public]               # bucket = prefixes anyone can read
# photos = ["public/"]
# [storage.private]
# photos = ["public/drafts/"]
# [storage.slow]                 # cheaper storage for rarely read files
# photos = ["originals/"]

# [build.repo]                   # build when you push to the platform's git remote
# url    = "https://github.com/you/my-app"
# branch = "main"

[routes]
"/api/*" = { service = "server",   name = "api" }
"/hello" = { service = "function", name = "hello" }
```

## Unknown keys

A key or table the platform doesn't know is **ignored without a word**, so a typo such as `spaa = true` does
nothing. The exceptions are `[volumes]`, `[mail]`, `[mail.inbound]`, `[mail.events]` and `[storage]`, where an
unknown key is refused. An unknown key or table at the top level also keeps the project folder from being served as a
[default site](static-sites.md), and the deploy says so.

## Top level and `[project]`

| Key | Default | Meaning |
|---|---|---|
| `domains` | `[]` | Custom domains or platform labels for the project ([Domains](domains.md)) |
| `project.name` | none | The project. Without it, pass `--project` |
| `project.ignore` | `[]` | Globs never uploaded or deployed; `jkbase.toml` itself is always kept ([Deploying](deploying.md)) |

## `[hosting]` and `[sites.<name>]`

With no `[sites.*]`, `[hosting] public` makes one site at `/`. Without `public`, the project folder is that site
only if the project declares nothing else that runs or serves; otherwise there is no site. See
[Static sites](static-sites.md).

| Key | Default | Meaning |
|---|---|---|
| `public` | `[hosting]`: see above. Required for a committed `[sites.*]` | Folder to serve |
| `spa` | `false` | Serve `index.html` for unknown non-asset paths |
| `headers` | none | Response headers, `[….headers]` and `[….headers."/path"]` |
| `function_egress` (`[hosting]` only) | open | `false` or a host list: ceiling for functions |
| `prefix` (`sites`) | `/` | Path the site is mounted at, at most 256 bytes |
| `domain` (`sites`) | none | Label or full domain whose root this site is |
| `build` (`sites`) | none | `"trunk"` builds the site; no other value |
| `source`, `context`, `exclude` (`sites`, with `build`) | `.`, `source`, none | As for servers |

At most 256 sites. Site names are 1 to 64 of `A-Z a-z 0-9 _ -`. `[hosting.headers]` beside `[sites.*]` is
refused.

## `[servers.<name>]`

See [Servers](servers.md).

| Key | Default | Meaning |
|---|---|---|
| `port` | **required** | The port your app listens on |
| `source` | `.` (the Dockerfile's folder if `dockerfile` is set) | Build subdirectory |
| `context` | `source` | Directory mounted for the build; `source` inside it |
| `exclude` | `[]` | Globs relative to `context`, left out of the build |
| `builder` | `"auto"` | `"auto"` or `"dockerfile"` |
| `language` | detected | `bun`, `node`, `rust`, `python`, `go`; not with `dockerfile` |
| `dockerfile` | `<source>/Dockerfile` | Path to the Dockerfile |
| `fetch_stage` | none | Stage that builds online (`dockerfile` only): at most 64 of `a-z 0-9 _ . -`, starting with a letter |
| `command` | detected | Start command; first item absolute |
| `health_check` | `path "/"`, `interval "10s"`, `timeout "5s"` | Accepted; the platform checks only that the port accepts connections |
| `volumes` | `[]` | `{ name, mount }` folders that stay ([Disks](disks.md)) |

Durations are `"10s"`, `"2m"` or a number of seconds; one that can't be read is replaced by a default.

## `[volumes]`

| Key | Default | Meaning |
|---|---|---|
| `size` | 1 GiB | Disk for all volumes, `"10GiB"`, `"512MiB"`, `"2G"` or bytes. Needs a server with `volumes` |

`KiB`/`MiB`/`GiB`/`TiB` are powers of 1024; `KB`, `MB`, `K`, `M` and so on powers of 1000.

## `[functions.<name>]`

See [Functions](functions.md), which are experimental.

| Key | Default | Meaning |
|---|---|---|
| `source` | **required** | Function directory |
| `language` | detected | `rust`, `javascript` (or `js`, `typescript`, `ts`) |
| `runtime` | `wasi-http` | Leave unset. `wasip1` is for old hand-built modules; the platform's build doesn't produce them |
| `schedule` | none | Five-field cron, UTC; name the weekdays |
| `egress` | open | `false`, or a list of exact host names; `[]` is refused |
| `exclude` | `[]` | Left out of the build |

Servers and functions together: at most 64, names as for sites.

## `[database]`

See [Databases](databases.md).

| Key | Default | Meaning |
|---|---|---|
| `schema` | **required** | Schema file |
| `rules` | none | Rules file: turns on end-user sign-in checks, deny by default |
| `size` | 1 GiB | Data disk size |
| `tier` | `colocated` | Or `dedicated`, a VM of its own |
| `engine` | `rhypedb` | The only value |

## `[l4.<name>]`

See [UDP services](udp-services.md). At most 5 per project.

| Key | Default | Meaning |
|---|---|---|
| `proto` | **required** | `"udp"` (`"tcp"` is refused at deploy) |
| `guest_port` | **required** | Port on `127.0.0.1`, not 0 |
| `idle_timeout` | 60 | Seconds, kept between 15 and 600 |
| `amp_k` | 0 (off) | Reply limit as a multiple of client bytes, at most 3 |

## `[mail.inbound]`

See [Receiving mail](receiving-mail.md). `[mail.events]` is read but a deploy with it is refused: it isn't
available yet.

| Key | Meaning |
|---|---|
| `route` | **required**: path that gets the POST: starts with `/`, only `A-Z a-z 0-9 / - _ . ~`, no trailing `/`, at most 256 bytes |
| `recipients` | **required**: 1 to 50 local parts: exact, a prefix ending `*`, or `*`; at most 64 bytes each |

## `[storage.*]`

Each table maps a bucket name to a list of prefixes; a prefix is `""` (everything) or ends with `/`, at most
1,024 bytes. A prefix goes in one table only, and the longest match wins. Unmatched keys are private. At most 100
buckets, 64 prefixes a bucket and 256 in all, counted over the access tables together and separately for `slow`.

| Table | Meaning |
|---|---|
| `storage.public` | Readable by anyone ([Public files](public-files.md)) |
| `storage.private` | Private again under a public prefix |
| `storage.signed` | Accepted, but does nothing yet |
| `storage.slow` | New writes go to slow storage ([Object storage](object-storage.md)); not beside a public prefix |

## `[build.repo]`

Turns on builds from a `git push` to the platform. See [Deploying](deploying.md).

| Key | Default | Meaning |
|---|---|---|
| `url` | **required** | Your repository |
| `branch` | `main` | Branch to build |

## `[routes]`

`"<path>" = { service = "server" | "function", name = "…" }`; both are required. The longest path wins, and at
most 1,024 routes. See [Domains and routing](domains.md).

> The name `rhypedb` is **reserved** for the managed database: a server, function, site or route target called
> `rhypedb` is rejected at deploy. Paths in the file are relative and may not contain `..`.
