# Static sites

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

## Multi-site hosting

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

## Built sites (Rust/WASM via Trunk)

A site can be **built server-side** instead of committed — point `build = "trunk"` at a Rust/WASM
frontend and the platform runs the build for you (no local toolchain):

```toml
[sites.app]
source  = "plotweb-web"   # a trunk frontend crate
context = "."             # monorepo: mount a wider tree so sibling path-deps resolve
build   = "trunk"
spa     = true
```
