# Static sites

jkbase serves the files of your build output over HTTPS. Point `hosting.public` at it and deploy:

```toml
[project]
name = "my-app"

[hosting]
public = "./dist"
spa = true   # client-side routing: fall back to index.html
```

```bash
jkbase deploy        # live at https://my-app.jkbase.app/
```

**Set `public`** to the folder that holds only what you want published. Everything in it can be downloaded by
anyone, except `jkbase.toml`, a `Dockerfile`, and `.git`, `node_modules` and `target` folders.

**Without `public`**, the project folder itself is served only if `jkbase.toml` declares nothing else that runs or
serves: no servers, functions, database, volumes, `[l4.*]` ports, `[mail]` or `[storage]`, and no top-level key or
table jkbase doesn't know (a mistyped `[function.x]`). Files and folders whose
names start with a dot (`.env`) are then left out, apart from `/.well-known`. A project that declares anything
else and names no `public` has no static files: a path nothing else answers gets `404`.

## How files are served

Files are served the way Apache or nginx would serve them: a folder serves its `index.html` (or `index.htm`,
or `index.shtml`), `/docs` redirects to `/docs/`, and names with spaces or other escaped characters work.
`.shtml` pages are served as HTML; server-side includes in them are not processed. The content type comes from
the file's extension. With `spa = true`, a path that matches no file gets `index.html`, unless it looks like an
asset (`.js`, `.css`, `.png`, `.wasm`, and so on), which gets `404`.

**Without waking your app.** The platform's proxy answers static files itself, so a sleeping project's site
loads with no start-up wait. When a project that also has a server is asleep, loading one of its pages starts
the app waking in the background.

## Caching

You don't configure caching; each file gets a `Cache-Control` by what it is:

| File | `Cache-Control` |
|---|---|
| HTML (`.html`, `.htm`, `.shtml`, `.shtm`) | `no-cache` (checked again each time) |
| Fingerprinted name: a part of 8 to 64 hex digits, as in `app-3f9c2b1a.js` | `public, max-age=31536000, immutable` |
| Anything else | `public, max-age=3600` |

Answers carry an `ETag`, so a browser that has the file gets `304 Not Modified`. Range requests work, one range
at a time.

## Compression

Text-like files are sent compressed, Brotli or gzip, whichever the browser accepts (`Accept-Encoding`). There
is nothing to configure.

- **Which files:** `html htm shtml shtm css js mjs json map webmanifest svg xml txt md csv wasm ttf otf ico
  bmp`, from 1 KiB to 128 MiB. A copy is kept only if it saves at least 10%.
- **When:** the copies are made in the background after a deploy, so a new file is briefly sent uncompressed.
- **Only for files the proxy serves itself.** Answers from your servers and functions are sent as your code
  writes them.
- **Ranges** are of the plain file, so a range request gets it uncompressed.
- **What it counts:** bandwidth counts the bytes actually sent. The copies count as stored (billed) bytes but
  never against your storage quota, and are removed when your project needs the room.

| Compression limit | |
|---|---|
| Originals compressed per deployment | 1 GiB, 4,000 files, largest first |
| CPU time for making copies | 20 minutes a day per project, 60 per account |
| Copies kept besides the served version | 2 GiB per project |

Past these, or when the storage quota is full, files are sent as they are.

On a self-hosted platform the proxy only serves files itself, and so compresses, once the operator turns it on
(see [Self-hosting](../self-hosting.md)).

## Several sites in one project

Several static directories, one project, prefix routing, and each site can claim its own subdomain or custom
domain:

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

A site you don't build on the platform **must** set `public` (a site with no `public` and no `build` is rejected
at deploy, so you can't publish your source tree by accident). The longest matching `prefix` wins, at a path
segment boundary: `/docs` serves `/docs` and `/docs/…`, never `/docsearch`. With any `[sites.*]`,
`[hosting] public` and `spa` are ignored.

A site with a `domain` is that host's **root**: it serves the whole host. Other sites still mount on that host
at their own `prefix` if they're bound to the **same** domain or to **none**, so one origin can carry an app
plus a separately built sub-app:

```toml
[sites.studio]               # https://my-app.jkbase.app/…
public = "./studio/dist"
spa = true
domain = "my-app"

[sites.play]                 # https://my-app.jkbase.app/play/… (its own SPA fallback)
build = "trunk"
source = "player"
prefix = "/play"
spa = true
```

A site bound to a *different* domain is never served on this host. See [Domains](domains.md) for custom
domains, and for how routes to servers and functions compete with sites.

## Response headers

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
`crossOriginIsolated` is then `true`. They also stop the page from loading other origins' files that don't
allow it and cut its link to sign-in popups, so no site gets them unless it asks.)

- **Paths** are matched against the address the visitor asked for, *below the site's `prefix`*: for a site at
  `/play`, `"/embed/*"` covers `/play/embed/…`. On a host bound with `domain`, the site bound to it (with
  several, the one with the shortest `prefix`) is the root, so its paths are the whole address; the others keep
  their `prefix` there. `"/"` is only the site's own address, not `/index.html`. Write a path as the file is
  named (`"/my file.js"`, no `%20`); a trailing `/` makes no difference; `*` is only allowed as the last part.
- **Which rule wins:** all rules that match apply together. When several set the same header, the most specific
  one wins: an exact path, then the deepest folder, then the site's own table.
- **Which answers:** every answer from the site's files, whatever the status: pages, the SPA fallback, partial
  (206) and unchanged (304) answers, folder redirects, 404 and other errors. Servers and functions set their
  own headers.
- **Refused at deploy**, naming the header: what jkbase sets itself (`Content-Type`, `Content-Length`,
  `Content-Encoding`, `Content-Range`, `Accept-Ranges`, `Location`, `Date`), caching (`Cache-Control`, `ETag`,
  `Last-Modified`, `Expires`, `Pragma`, `Age`, `Vary`, `Cache-Status`, `Cache-Tag`, `CDN-*`, `Surrogate-*`),
  `Set-Cookie`, `Clear-Site-Data`, `Strict-Transport-Security`, `Alt-Svc`, connection headers (`Connection`,
  `Upgrade`, `Proxy-*`, …) and `X-Jkbase-*`.
- **Limits** per site: 64 headers, 32 paths, 8 KiB in all; 1024 headers and paths, 64 KiB, over all sites of a
  project. Values are plain ASCII on one line.

> A browser keeps a file with a fingerprinted name (`app-3f9c2b1a.js`) for a year, together with the headers it
> came with. If you add headers such as `Cross-Origin-Embedder-Policy` to a site people already use, make sure
> its worker scripts get new names in that deploy: a cached copy without the header won't start as a worker.

## Built sites (Rust/WASM via Trunk)

A site can be **built on the platform** instead of committed. Point `build = "trunk"` at a Rust/WASM frontend
and the platform runs the build for you (no local toolchain):

```toml
[sites.app]
source  = "crates/web"    # a trunk frontend crate
context = "."             # monorepo: mount a wider tree so sibling path-deps resolve
build   = "trunk"
spa     = true
```

`source` defaults to `.`, and `context` and `exclude` work as they do for [servers](servers.md). The compiler
follows your `rust-toolchain.toml`. `trunk` is the only `build` value.

## Public object storage files

Files your app writes at run time don't belong in a site; see [Public files](public-files.md).

## What isn't there

- No custom cache rules, redirects or rewrites (apart from the folder redirect and the SPA fallback).
- No server-side includes, and no compression of server or function answers.
- A project over its monthly bandwidth is stopped, static files included; see [Quotas](quotas.md).
