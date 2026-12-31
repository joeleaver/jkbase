# Object storage (S3-compatible)

Every project gets its own **S3-compatible object store** at `https://storage.<domain>` (on the hosted platform,
`storage.jkbase.app`). Auth is AWS **SigV4** with per-project access keys, so the AWS SDKs, `aws s3`, `rclone`
and friends work: point them at the endpoint with **path-style** addressing and region **`us-east-1`**. One
project's key can't see another's buckets.

Objects are private. To let anyone download some of them, see [public files](public-files.md).

## Quick start

```bash
jkbase access-key issue --label ci      # prints endpoint + id; the secret is shown ONCE, save it
export AWS_ACCESS_KEY_ID=JKBA... AWS_SECRET_ACCESS_KEY=... AWS_DEFAULT_REGION=us-east-1
S3="aws --endpoint-url https://storage.jkbase.app s3"

$S3 mb s3://uploads
$S3 cp hello.txt s3://uploads/hello.txt
$S3 ls s3://uploads/
$S3 presign s3://uploads/hello.txt --expires-in 900     # a 15-minute link
```

`jkbase access-key list` shows ids and labels (never secrets), and `jkbase access-key rm JKBA...` revokes one.
The console's Storage tab does the same, and lets you browse, upload and download.

## What's supported

- **Buckets:** create, delete (empty only), head, list. Names are 3–63 characters of `a-z`, `0-9` and `-`, not
  starting or ending with `-`.
- **Objects:** `PUT` / `GET` / `HEAD` / `DELETE`, with MD5 ETags, content type, last-modified and cache-control.
  `GET` takes one `Range` and `If-None-Match` / `If-Modified-Since`. An object write needs a `Content-Length`
  (411 without).
- **Multipart uploads:** initiate, upload part, complete, abort, and list uploads (not their parts).
- **Listing:** `ListObjects` v1 and v2, with prefix, **delimiter** (folder-style) and pagination.
- **Server-side copy:** `CopyObject` and `UploadPartCopy` within the project, up to 5 GiB per copy or part, so
  `aws s3 mv` works. The source conditions (`x-amz-copy-source-if-*`), `x-amz-metadata-directive` and
  `x-amz-copy-source-range` on a part are honoured. A copy counts towards the storage quota like an upload. The
  answer comes once the copy is stored, so success means it is there; copy large objects in parts if your client
  doesn't wait long. A project runs 4 copies at a time; more wait up to 20 seconds, then get `503 SlowDown`.
- **CORS:** a per-bucket configuration (the `?cors` subresource), so browsers can upload directly.

### Presigned URLs

Time-limited `GET` and `PUT` links that need no SDK on the client, at most 7 days. A copy can't be made with one.

### Create-only writes

`If-None-Match: *` on a `PUT`, or on completing a multipart upload, stores the object only if nothing has that
name, and answers `412 PreconditionFailed` otherwise. Of several writers at once, one succeeds. A presigned URL
can't enforce it: whoever has the link chooses whether to send the header.

### What gets refused

- **`501 NotImplemented`:** tags, ACLs, versions and other sub-resources (`?tagging`, `?acl`, `?versionId=`...;
  only reading an object's tags answers, with none); any other condition on a write (`If-Match`, an `ETag` in
  `If-None-Match`, `x-amz-if-match-*`), which is refused, never ignored; and a write or delete with a query
  parameter jkbase doesn't know.
- **`412 PreconditionFailed`:** a create-only write over an existing object.

### Upload forms

A plain body works, and so does the `aws-chunked` framing that current AWS SDKs and the AWS CLI use: unsigned
with a trailing checksum, or signed chunks with or without one. The checksum (CRC32, CRC32C, CRC64NVME, SHA-1 or
SHA-256) and every chunk signature are verified; an upload that is incomplete or doesn't match stores nothing.
Signed chunks need an `Authorization` header, so not a presigned URL. Other `STREAMING-…` forms (SigV4A, for
one) and other trailing checksums get `501`. A large upload in chunks of a few bytes each is refused.

A jkbase server too old for `aws-chunked` stores the framing as part of the file. For such a server, set
`AWS_REQUEST_CHECKSUM_CALCULATION=when_required` and `AWS_RESPONSE_CHECKSUM_VALIDATION=when_required` (or
`request_checksum_calculation = when_required` in the AWS config file).

## SDKs

Any AWS SDK works with path-style addressing and region `us-east-1`. Two small clients of our own live in this
repository; neither is published to a registry.

**JavaScript** ([`sdk/js`](../../sdk/js), `@jkbase/objectstore`, copy it into your project): no dependencies,
for Node 18+, Deno and browsers. It is deliberately minimal: `createBucket`, `putObject`, `getObject`,
`deleteObject`, `listObjects` and `presignedGet`. No multipart, no presigned `PUT`, and `listObjects` returns the
keys of the first page only (up to 1,000, as written in the XML, so `&` comes back as `&amp;`).

```js
import { ObjectClient } from "./objectstore.mjs";

const s3 = new ObjectClient("https://storage.jkbase.app", accessKeyId, secretAccessKey);
await s3.createBucket("uploads");
await s3.putObject("uploads", "hello.txt", "hi", "text/plain");
const bytes = await s3.getObject("uploads", "hello.txt");            // Uint8Array
const url = await s3.presignedGet("uploads", "hello.txt", 900);      // 15-minute link
```

**Rust** ([`sdk/rust`](../../sdk/rust), `jkbase-objectstore-client`, a git dependency): buckets, streaming
objects, multipart, presigned `GET` and `PUT`, paged listing and typed errors.

```toml
jkbase-objectstore-client = { git = "https://github.com/joeleaver/jkbase" }
```

```rust
use jkbase_objectstore_client::ObjectClient;

let s3 = ObjectClient::new("https://storage.jkbase.app", access_key, secret);
s3.create_bucket("assets").await?;
s3.put_object("assets", "hello.txt", b"hi".to_vec(), "text/plain").await?;
let body = s3.get_object_bytes("assets", "hello.txt").await?;
```

Never put a secret access key in code that runs in a browser. Sign a link on your server and hand that out.

## What counts

Stored objects count toward your project's **storage quota**, together with deployments and data disks, and so do
parts of unfinished multipart uploads. See [quotas](quotas.md).

Downloads from `storage.` are counted per project and shown by `jkbase usage` and in the console, beside the
bandwidth. The figure is **only shown**: it doesn't count toward your monthly bandwidth, and no download is
refused because of it. It covers the headers and content sent in answer to a `GET` or `HEAD` with a valid key or
signed link (listings and errors such as 404 too, but not the platform's own 5xx), and the part sent of a
download that broke off. Downloads during your builds are in it. Uploads aren't, nor are downloads by apps
running on the platform, yours or another's: those are already in that app's VM traffic.

## Slow storage tier

Cheap storage for files you rarely read: usually a fraction of a second slower to the first byte, then normal
speed, with no restore request.

**It isn't offered on jkbase.app at the moment.** Don't plan on it. It needs the operator to set it up on the
server and give your project a slow budget; a budget of 0 (the default) means off, and a slow upload is refused
with `InvalidStorageClass`. What follows is how it works where it is on.

Put files there with the standard S3 header:

```bash
aws s3 cp big.tar s3://archive/big.tar --storage-class STANDARD_IA \
  --endpoint-url https://storage.jkbase.app
```

or make whole prefixes slow in `jkbase.toml`, from the next deploy (new writes only; a prefix written slow stays
slow even if the upload says `STANDARD`):

```toml
[storage.slow]
archive = [""]                # the whole bucket ("" must be written out)
assets  = ["raw/", "old/"]    # just these prefixes
```

- **Price** the estimate uses: $12 per TB-month stored and $10 per TB read, a TB being 10^12 bytes. Every slow
  object counts for at least 30 days from its write, also if you delete or overwrite it sooner. Reads count the
  bytes fetched from the provider in whole 64 KiB chunks.
- **Budget:** the slow bytes your account may hold across its projects (each project's budget adds to the total),
  including early-deleted bytes still inside their 30 days. Past it, uploads get `507 QuotaExceeded`.
- **Read cap:** slow bytes you may read per month; past it, reads get `403 QuotaExceeded` until the month ends.
  A cap of 0 means no slow reads.
- **Private only.** Slow objects are never public. A presigned link to one lasts at most 1 hour.
- **See where you stand** with `jkbase slow-tier` or the Slow storage tier card on the console's Storage tab.
- **Moved files count twice for a short while.** The local copy stays until the remote one has been read back and
  the next confirmed backup of the storage index, usually nightly, covers the move. Until then the file also
  counts as standard storage ("Awaiting release").
- **What you get:** encrypted with a per-project key, and **one copy**. Once the local copy is freed, losing the
  provider copy loses the file. Deleting is final, and the slow tier is not a backup of itself.

## Limits

| Limit | Value | Past it |
|---|---|---|
| Storage per project (all of it, not only objects) | 16 GiB by default | `507 QuotaExceeded` |
| Objects per project | 1,000,000 by default | `507 TooManyObjects` |
| Buckets per project | 100 by default | `409 TooManyBuckets` |
| Object key | 1,024 bytes | `400 KeyTooLongError` |
| Multipart part | numbers 1–10,000, at least 5 MiB except the last | refused |
| Unfinished multipart uploads | 1,000 per project | `503 SlowDown` |
| One server-side copy or copied part | 5 GiB | refused |
| One upload request | 30 s without data, and 1 hour or more in all (up to 6 h for very large ones) | the upload fails |
| Presigned URL | 7 days (1 hour for a slow object) | refused |

## What isn't there

- Object tags, ACLs, versioning, lifecycle rules.
- Virtual-host-style addressing and other regions: use path style and `us-east-1`.
- A published package for either of our clients.
- A limit enforced on downloads from `storage.`.

To back objects up off the server, see [backups](backups.md).
