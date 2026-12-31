# Servers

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

Then send it some traffic with a `[routes]` entry (see [Routing](domains.md)). A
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

## Monorepos & workspaces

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

## Build memory

Each target builds in its own VM with **4 GiB of RAM** by default. A build that needs more is
OOM-killed inside that VM, and the deploy says so — `build ran out of memory: the 4096 MiB build VM
OOM-killed 1 process` — rather than failing with a bare exit status. Fat LTO, `codegen-units = 1`
and several large wasm crates linking at once are the usual culprits; trim those, or ask the
platform operator to raise the project's build memory.

## Only what changed gets rebuilt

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
