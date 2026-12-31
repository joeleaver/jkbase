# `jkbase.toml` reference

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
