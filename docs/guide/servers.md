# Servers

A server is your own program, listening on a port inside your project's microVM. By default the platform
**builds it from source**: push the code, the language is auto-detected, and the build happens on the platform
in a throwaway microVM.

```toml
[project]
name = "my-app"

[servers.api]
source = "./server"           # build subdir (default ".")
port = 8080                   # REQUIRED
volumes = [{ name = "data", mount = "/app/data" }]   # optional: keep these files

[routes]
"/api/*" = { service = "server", name = "api" }
```

```bash
jkbase deploy                 # https://my-app.jkbase.app/api/…
```

## Sending it traffic

A server receives **only** the paths a `[routes]` entry sends it. Nothing is routed by default, even in a
project with no `[hosting]`/`[sites.*]`: without a route every request answers `404 Not Found`. To send every
path to one server:

```toml
[routes]
"/" = { service = "server", name = "web" }
```

Longer route prefixes still win over `"/"`. Static sites share the same rule: the **longer prefix wins**
between a route and a site, and a tie goes to the route. So a `"/"` route keeps `/` (even with a site at `/`),
while a site at a longer prefix is served beside it, which is handy for legacy folders that keep their paths
next to an app:

```toml
[routes]
"/" = { service = "server", name = "web" }

[sites.games]                # https://my-app.jkbase.app/games/…
public = "./legacy/games"
prefix = "/games"
```

Paths under `/_jkbase` are reserved for the platform: from the internet they always answer `404 Not Found`, on
every host, whatever your routes say. The platform itself still reaches them inside your VM; that is how
`[mail.inbound] route = "/_jkbase/mail"` [gets your mail](receiving-mail.md).

WebSocket and other HTTP upgrades are passed through to servers, except upgrades to HTTP itself (`h2c`), SPDY or TLS.

## What your app gets

- **`PORT`**: your `port`. Listen on it, on `0.0.0.0` or `127.0.0.1`.
- **Your [secrets](secrets.md)** as environment variables, over any build-provided variable of the same name.
- **`HOME`, `HOSTNAME`, `PATH`**, which secrets can't override.
- Bun and Node servers also get `NODE_ENV=production`; Python servers get `PYTHONUNBUFFERED=1`.

## Languages and the start command

| Language | Detected from | Version | Starts with |
|---|---|---|---|
| Bun | `bun.lock`, `bun.lockb`, `bunfig.toml`, `"packageManager": "bun@…"` or `engines.bun` | 1.3 | `bun run start`, else `module`/`main`, else `server.ts`, `index.ts` and the like |
| Node | `package.json` (npm, pnpm, yarn) | 24 | a `start` script that is plain `node …`, else `main`/`module`, else `server.js`, `index.js` and the like |
| Python | `requirements.txt`, `pyproject.toml`, `setup.py` | 3.12 | `app.py`, `main.py`, `server.py`, `run.py`, else `src/app.py`, `src/main.py`, `src/server.py` |
| Rust | `Cargo.toml` | 1.95, or your pin | the built binary |
| Go | `go.mod` | 1.24 | the built binary |

Set `language = "bun" | "node" | "rust" | "python" | "go"` to skip detection. Bun and Node run your `build`
script if there is one. Python doesn't use a `Pipfile`. When the default guess is wrong or there is none, set
`command`; the first item must be an absolute path:

```toml
command = ["/opt/bun/bin/bun", "run", "start"]
```

With several Rust or Go binaries, the one named after the package or module is started.

## Health and start-up

The platform starts your process and watches that **your port accepts TCP connections**, checked every 5
seconds. `health_check = { path = "/health", interval = "10s", timeout = "5s" }` is accepted, but no HTTP
request is made to that path at present.

- Requests that arrive while the app starts wait for it, for up to 30 seconds. After that they get `503` with
  `Retry-After`.
- A process that exits is restarted, waiting 1, 2, 4 … up to 60 seconds between tries. Requests meanwhile get
  `503`.

## Sleep and wake

A project with no traffic for a while (5 minutes by default; the operator sets it) goes to sleep, and the next
request wakes it. Waking usually resumes the app where it was, but it can also boot fresh, so keep nothing
important only in memory. A WebSocket or streaming response that moves data keeps the project awake; a silent
one doesn't. Scheduled [functions](functions.md) and [UDP](udp-services.md) traffic wake it too.

## Volumes

A `volumes` entry keeps the folder at `mount` across deploys, restarts and sleep; everything else the app
writes is lost. Volumes are folders on one data disk per project:

```toml
[volumes]
size = "10GiB"                # default 1 GiB; counts in full against the storage quota, never shrinks
```

Sizing, sharing and backups are in [Disks](disks.md).

## Bring your own Dockerfile

The escape hatch. The platform builds it *on its side* with [buildah](https://buildah.io/), still no Docker on
your machine, and runs the resulting image. Omit `language` (the image brings its own runtime; setting both is
rejected); `dockerfile` defaults to `<source>/Dockerfile`; `port` stays authoritative for routing:

```toml
[servers.api]
builder = "dockerfile"
dockerfile = "./Dockerfile"
port = 8080
```

The whole build normally runs inside the 600 s network window. For a longer build, split the Dockerfile so the
steps that download come first, in a named stage, and set `fetch_stage`: that stage builds online, then the
network is sealed and the rest builds offline, up to the project's build timeout. A later stage that needs the
network fails, naming the step; every fetch-stage step must be reproducible, since the offline phase starts by
checking it rebuilds to the same image.

```toml
[servers.api]
builder = "dockerfile"
fetch_stage = "deps"          # FROM rust:1.95 AS deps … RUN cargo fetch --locked
port = 8080
```

With `fetch_stage` set, `ADD <url>` and `ADD <git remote>` are refused in every stage (buildah downloads them
again to check its layer cache, so they can never be reused offline): download with `RUN curl …` in the fetch
stage instead, and `COPY` your own files. A build without `fetch_stage` runs online and is unaffected.
`ONBUILD` instructions inherited from a base image aren't checked, so a base's `ONBUILD ADD <url>` or
`ONBUILD COPY --from=<image>` fails offline in the second phase.

## Rust toolchain

Rust servers and `build = "trunk"` sites build with the compiler your repo pins: a `rust-toolchain.toml` (or
legacy `rust-toolchain`) in the build dir or any parent up to `context` is honoured, so the builder runs the
same toolchain as your dev box and CI:

```toml
# rust-toolchain.toml
[toolchain]
channel = "1.99.0"            # stable | beta | nightly[-YYYY-MM-DD] | a release like "1.99.0"
targets = ["wasm32-unknown-unknown"]
```

It's installed from the official Rust dist server during the build's network-up fetch phase and cached per
project (the first build on a new version downloads it once). `channel`, `targets` and `components` are
honoured (the `minimal` profile is always used); a custom `path` toolchain is refused, as is anything older
than Rust 1.70. A `-x86_64-unknown-linux-gnu` host suffix is accepted. With no pin, the builder's baked
toolchain is used. A floating channel (`stable`, `beta`, `nightly`) resolves at build time, but a new upstream
release alone doesn't trigger a rebuild: unchanged source is reused as-is. Pin an exact release for
reproducible builds.

## Native dependencies

The Rust server builder carries a C toolchain (gcc, make), `pkg-config`, CMake 4, the OpenSSL 3 headers and
git, so `-sys` crates that compile C with `cc`, find OpenSSL through pkg-config, or drive CMake (such as
`aws-lc-sys`, behind `aws-lc-rs`) build as they do on your machine. A server that dynamically links a library
from the builder (openssl, say) gets that library shipped with its build. Rust functions and `build = "trunk"`
sites have the same C toolchain and CMake for their build scripts. There's no per-app system package list: a
crate that needs another system library needs a Dockerfile. A crate with a pre-3.5 `CMakeLists.txt` fails on
CMake 4 as it does anywhere; set `CMAKE_POLICY_VERSION_MINIMUM = "3.5"` in its `.cargo/config.toml` `[env]`.

## Monorepos and workspaces

By default a target is built from **just its `source` subdir**: that subdir is all that's mounted in the build
VM. So a crate or package that depends on an **in-repo sibling** by relative path fails to build, because the
sibling lives outside the mount.

Add **`context`**, the directory mounted as the build root, exactly like a **Docker build context**. `source`
is then the working directory *within* it:

```toml
[servers.api]
source  = "crates/api"   # WHERE the build runs (the app dir)
context = "."            # WHAT is mounted as the build root (the whole workspace)
port    = 8080
```

Now the whole workspace is mounted, so `../common` resolves. This works the same for Rust workspaces,
pnpm/yarn/npm workspaces, Go multi-module repos, Python monorepos and `build = "trunk"` sites.

`context` defaults to `source`, so **omitting it changes nothing**. `source` must live **inside** `context`,
and both must be relative paths inside the project (no `..`, no absolute paths). Keep `context` no wider than
the path dependencies require: a wide one mounts more of your repo into the build.

## Only what changed gets rebuilt

Each target is keyed by exactly what goes into it: the tree mounted in its build VM, its build settings and the
toolchain image. Deploy again and a target whose key is unchanged **reuses the artifact its last build
produced**, with no build VM and no build minutes. The CLI marks it:

```
  [server] api — succeeded (reused — inputs unchanged)
  [static] app — succeeded
```

On a wide `context`, unrelated edits (your docs, your `jkbase.toml`) still rebuild, because they're inside the
mounted tree. Name them with **`exclude`**: globs relative to the context, Docker-context style (`*` stays
inside one path segment, `**` crosses them). A deploy tells you which paths are worth excluding.

```toml
[servers.api]
source  = "crates/api"
context = "."
exclude = ["site", "docs", "*.md", "jkbase.toml"]   # not mounted, not part of the key
port    = 8080
```

Excluded paths leave the build mount *and* the key together, so a reuse can never be stale, but they really are
gone from the build, so exclude only what this target doesn't use. The app ships with its source tree, so
excluding a folder your server reads at run time makes it missing in production.

Nothing is excluded for you. `jkbase deploy --rebuild` builds every target from scratch (`--no-cache` also
drops the build cache), and a cached artifact is never reused for longer than a week, so an unpinned dependency
or a Dockerfile `FROM` still gets re-resolved regularly. See [Deploying](deploying.md) for what a deploy
uploads.

## Limits

| | |
|---|---|
| App VM | 4 vCPUs, 3 GiB of memory, shared by your servers and functions |
| Build VM, per target | 4 vCPUs, 4 GiB of memory |
| Build network window | 600 seconds |
| Build time, per target | 30 minutes in all |
| Build minutes | 1,000 a month per project by default ([Quotas](quotas.md)) |
| Servers and functions together | 64 per project |
| Data disk | 1 GiB by default, within the storage quota |

A build that runs out of memory is stopped and the deploy says so (`build ran out of memory: the 4096 MiB
build VM OOM-killed 1 process`). Fat LTO, `codegen-units = 1` and several large wasm crates linking at once are
the usual causes; trim those, or ask the platform operator to raise your project's build memory, time or CPUs.

## What isn't there

- No autoscaling and no second copy: one VM per project.
- No shell or SSH into the VM.
- No HTTP health check, and no per-app system packages outside a Dockerfile.
