# Object storage (S3-compatible)

Every project gets its own **S3-compatible object store** at `https://storage.<domain>` (e.g.
`storage.jkbase.app`). Auth is AWS **SigV4** with per-project access keys, so the AWS SDKs, `aws s3`,
`rclone`, and friends work out of the box — pointed at your jkbase endpoint with **path-style**
addressing and region **`us-east-1`**. Buckets and objects are isolated to the project that owns the
key; another project's credentials can't see them.

Object keys can be up to **1024 bytes** (the S3 limit); a longer key is refused with S3's
`KeyTooLongError` (400).

## Issue an access key

```bash
jkbase access-key issue --label ci      # prints endpoint + id; secret is shown ONCE — save it
jkbase access-key list                  # ids + labels (secrets never shown)
jkbase access-key rm JKBA...            # revoke
```

## What's supported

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

## SDKs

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

## Slow storage tier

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
