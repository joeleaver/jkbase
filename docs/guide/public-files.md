# Public files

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
