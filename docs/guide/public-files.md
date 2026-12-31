# Public files

Objects in [object storage](object-storage.md) are private unless you say otherwise. Name a bucket, or prefixes
in it, in `jkbase.toml`, and from the next deploy anyone can download them at
`https://<project>.files.jkbase.app`, without a key and without waking your app. Use it for game builds,
installers, images and other large files.

## Quick start

`jkbase.toml`:

```toml
[project]
name = "my-app"

[hosting]
public = "./public"

[storage.public]
assets = ["game/"]

[storage.private]
assets = ["game/drafts/"]     # a private hole in a public prefix
```

Deploy, make the bucket, upload a file and fetch it:

```bash
jkbase deploy
jkbase access-key issue --label upload          # see object-storage.md; save the secret
export AWS_ACCESS_KEY_ID=JKBA... AWS_SECRET_ACCESS_KEY=... AWS_DEFAULT_REGION=us-east-1
S3="aws --endpoint-url https://storage.jkbase.app s3"
$S3 mb s3://assets
$S3 cp level-1.pak s3://assets/game/level-1.pak --cache-control "public, max-age=300"
curl -I https://my-app.files.jkbase.app/assets/game/level-1.pak
```

On a self-hosted platform the address is `https://<project>.files.<domain>`, and it exists only once the
operator switches it on ([files-address.md](../files-address.md)).

## What is public

`[storage.public]` and `[storage.private]` map a bucket name to a list of prefixes.

- A prefix is `""` (the whole bucket) or ends in `/`. You can't name a single file.
- The longest prefix that matches a key wins. A key no prefix matches is private.
- The same prefix in two tables is refused, as is a public prefix that overlaps `[storage.slow]`.
- `[storage.signed]` is accepted but **does nothing yet**: there are no signed public links. For a time-limited
  link use a [presigned URL](object-storage.md#presigned-urls).
- Slow-tier objects are never public.

## When a change takes effect

- **Opening or closing files** takes a deploy. Files closed by a deploy are refused from the moment it takes
  over, and running downloads of them end within seconds.
- **A rollback never opens anything.** It leaves public only what both the current and the older version make
  public. Deploy again to open more.
- **Deleting a file** needs no deploy: new requests get 404 and running downloads end within seconds.
- **Overwriting a file** lets running downloads finish with the old version. New requests get the new one.
- Browsers, and the [CDN](#the-cdn) if the project is on it, may keep a copy for a while; see
  [Caching](#caching).

## Requests and answers

`https://<project>.files.jkbase.app/<bucket>/<key>`

- **`GET` and `HEAD` only** (anything else is 405). There is **no listing** and **no query string** (400), so no
  `?v=2` to bust a cache: give a changed file a new name.
- Encode spaces and other special characters as usual. A key with a `.` or `..` segment, `//`, `\`, `%` or a
  control character has no public address (400).
- Everything that isn't public gives the same 404 as a file that doesn't exist.
- **Ranges:** one `Range` per request (206, or 416 if it is past the end); several ranges get the whole file.
  Resume with `If-Range` and the `ETag`; `If-None-Match` and `If-Modified-Since` give 304. `If-Range` with a
  date is ignored and the whole file is sent.
- **Headers:** `Content-Type` is the object's (else `application/octet-stream`), plus `ETag`, `Last-Modified`,
  `Cache-Control` and `Accept-Ranges`. Every answer has `Content-Security-Policy: sandbox` and `nosniff`, so an
  HTML or SVG file runs no scripts here. Put web pages on your [site](static-sites.md).
- **CORS:** any site may load the files (`Access-Control-Allow-Origin: *`, no credentials), including one that
  needs cross-origin isolation. Scripts can read `ETag`, `Content-Range` and `Accept-Ranges`. There is no
  preflight: `OPTIONS` is 405, so a script on another site can't send headers that need one (`If-Range`,
  `If-None-Match` and custom headers, for example). Bucket CORS settings don't apply to this address.
- A file no one is taking (under 64 KiB a minute) has its connection closed.

## Caching

The object's own `Cache-Control` is sent. Without one it is `public, max-age=60`. A browser keeps a file for
that long after you overwrite, delete or close it. For files whose name changes with their content, upload with
`public, max-age=31536000, immutable`. For files that must stop at once, use a short `max-age` or `no-cache`.

## Errors and retrying

**Anything that downloads many or big files, an installer for example, must retry 429 and 503** after the
seconds in `Retry-After` (5), and resume what breaks off with `Range` and `If-Range`. A server restart ends
downloads, and when all download places are taken, a very slow one may be ended to make room.

| Status | Meaning |
|---|---|
| 402 | Your project is over its monthly bandwidth; running downloads end too |
| 404 | Not found, not public, or no such project |
| 429 | Too many requests for this project right now |
| 503 | Too many downloads at once, or the server is busy (also just after a restart, while your store opens) |

## The CDN

A project can also be served through a CDN. The address stays the same, and what is public stays the same.
**You can't switch it on yourself:** the platform operator gives your project a monthly CDN budget and switches
it on. Ask for one. Switching takes a few minutes, and files come from jkbase meanwhile.

As the owner you can look, with `jkbase cdn` or the CDN card on the console's Storage tab: whether it is on, the
budget used this month, how fast it is going, bytes delivered and fetched, warnings, and earlier months. Setting
the budget, switching it on or off and managing the CDN are the operator's
([cdn-operations.md](../cdn-operations.md)).

**How long a changed or deleted file may still be served.** Writing or deleting an object, or a deploy that
closes files, tells the CDN to drop its copy. It tells it again one to three minutes later. The CDN guarantees
no time for that, so count on **at most about ten minutes**, plus whatever your own `Cache-Control` allows in
visitors' browsers. The CDN itself keeps a copy for five minutes at most before asking again. With `no-cache`,
`private` or `max-age=0` neither it nor the browser behind it keeps anything.

**The budget.**

- It counts what the CDN delivers and what it fetches from jkbase. CDN bytes count against the budget, not your
  bandwidth quota.
- You are warned at 50, 80 and 95%, and when it is expected to end within 24, 6 or 1 hours. Warnings show in the
  console and `jkbase cdn` only: **nothing is mailed to you**. Watch it yourself during a launch.
- **At 100% the files stop being served** until the operator raises the budget or the month ends. They don't fall
  back to jkbase.
- It isn't a hard stop: the figures run behind the traffic, so a little more may be delivered.
- The dollar figure shown is what the traffic costs at the CDN's list price. jkbase itself bills nothing.
- If your project is over its bandwidth quota, the CDN can't fetch files from jkbase either.

## Limits

| Limit | Default | Past it |
|---|---|---|
| Requests per project | 500 a second, 5,000 at once after a quiet spell; 404s count | 429 |
| Downloads at once per project | 1,024, fewer when the server is busy | 503, or a slow one ends |
| Bandwidth | your monthly cap (100 GiB by default) | 402 |
| Public, signed and private prefixes | 100 buckets, 64 prefixes per bucket, 256 in all | the deploy is refused |

The operator can raise the first two for one project. Downloads count towards your
[bandwidth quota](quotas.md).

**Before a launch:** check that your cap fits (100 GiB is about 48 installs of 2.1 GiB), and download each file
once so it is in memory.

## What isn't there

- No listing, no query strings, no custom domain for the files address, no `Content-Disposition` or other custom
  headers.
- No signed public links.
- No way to switch the CDN on or off yourself, and no cache purge command.
