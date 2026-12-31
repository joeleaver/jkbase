# Serving static files and large files without the VM

> Status: Part A is built: static files of running and sleeping projects, compressed, under limits, with a
> switch that needs no restart. Which projects it serves is the operator's
> setting; the way there is in `static-edge-rollout.md`. Part B is a proposal. Written 2026-12-17 from `main` at `0074de6`.
> Decisions still open are in "Decisions for Joe".

## Goals

Joe's list, 2026-12-17:

1. No cold start for a static page or file.
2. Traffic spikes don't take a site, or its neighbours, down.
3. A build running in the background doesn't slow visitors down.
4. Large files work well: games and game assets for Playweft and DevelUp.

Not goals here: caching what a tenant's server or function answers, serving HTML from many regions, and
surviving the loss of the host. The last belongs to the HA arc.

## What happens today

- A request for any file goes proxy → project VM → `jkbase-agent`, which reads the file inside the VM
  (`crates/jkbase-agent/src/static_server/`). A sleeping project is woken first.
- The agent reads the **whole file into guest memory** before the first byte leaves. Range requests read
  only their slice.
- It sends `ETag`, `Last-Modified`, `Cache-Control` and handles ranges and 304s. Nothing is compressed.
- The edge speaks HTTP/1.1 only, so a browser opens about six connections per host.
- The files a VM serves are also ordinary files on the host: the live version's tree,
  `hosting/<project>/live/` (the staged root, or `_site_<name>/` per site).
- Bandwidth is metered on the VM's TAP device. The object store (`storage.`) runs in the server process,
  so **its downloads are not counted** against the bandwidth cap. (Since then they are counted and shown;
  see "Metering, quota and waking".)
- The object store has no public reads. Every GET needs a key or a signed link.

Measured from the dev box on 2026-12-17, a few requests each, so examples rather than statistics:

| Request | Result |
|---|---|
| `playweft.jkbase.app/play/`, first try | 7.0 s to first byte. Probably a wake, not confirmed in the logs |
| The same page, next two tries | 0.40 s and 0.24 s |
| Playweft's game engine (38.0 MB `.wasm`) | 2.4 s to first byte, 4.3 s in total, sent uncompressed |

From production logs, 2026-12-14 to 17: of 1,920 wakes from snapshot, 146 took 3 s or more and the worst
took 24 s. How many of those wakes were for static files has not been measured.

### How the large files travel

- **Playweft, engine:** a static site file. Its name carries a content hash, so repeat visits are free.
- **Playweft, game assets:** objects in our store, keyed `projects/{id}/{content hash}`. The page asks
  `pw-store` for a link, which is signed for 15 minutes. Every link is different, so no shared cache could
  ever reuse a download. Playweft keeps its own copy in the browser. One game's first visit is about 143 MB
  (Overboard card `cmrcm5ses0003k4f3gkh49x7b`).
- **DevelUp:** it hosts other people's browser games under `*.develup.stream`, sending COOP/COEP headers
  where a game needs them. It chooses how to store and send game files. A public bucket behind the CDN (Part B)
  is one choice open to it, as to any tenant; Part C is another.

## The plan in one paragraph

**Part A:** the proxy serves static sites itself from the host's copy, compressed, without touching the VM.
That covers goals 1–3 for every tenant with no change on their side. **Part B:** a tenant can mark stored
files public, at stable addresses, and a CDN can sit in front of them. That covers goal 4. **Part C:** an
app can tell the proxy "send this stored file", so it can check permission and set headers without carrying
the bytes. **Part D:** a site whose pages an app writes while it runs, such as a ferropress blog, is served
from a bucket the same way, so its pages don't wait for the VM either. Build A first. B and D need A's byte
counting and file serving. C waits for an app that needs it.

## Part A: the proxy serves static sites

### Choosing who answers

The deployed tree holds the routing tables the agent uses (`_routes.json`, `_sites.json`). The **whole
decision** moves to a shared crate, so proxy and agent cannot disagree: the selection code in
`jkbase-agent/src/routing.rs`, the route loop and `/functions` handling in `http.rs`, and the file rules in
`static_server/`. Then, per request:

- `/_jkbase/*`, an upgrade, or a method other than GET and HEAD → VM.
- The deeper prefix wins, and a tie goes to the route, as today. So with a server at `/` and a site at
  `/games`, `/games/x` is static and everything else goes to the VM. `/functions/{name}` counts as a route at
  `/functions`.
- If a server route wins, the VM answers even when that server is not running. The agent may then fall
  through to the site, and only it can know that.
- Anything the proxy will not resolve with certainty (a symlink, an unusual path) → VM.
- Otherwise the proxy answers: the file, a 304, a range, a folder redirect, the SPA page or a 404.

So the VM stays a correct fallback for everything, and the feature can be switched off at any time.

### Which version

The proxy must not follow `live`. A deploy repoints `live` *before* the old VM stops, and a refused deploy
points it back. The proxy would briefly serve new pages against the old server, or pages from a deploy that
never happened. Instead:

- An in-memory table maps project → served deployment. It changes at the deploy's **commit point**: once the
  deploy can no longer be refused and undone, when the old VM is torn down. If the new VM then fails to boot,
  `live` and the table both stay on the new version, as they do today.
- The store must persist that entry itself: deployment ID, version and activation time, written at the commit
  point by deploys **and rollbacks**. Boot rebuilds the table from it. Today's records aren't enough: the current
  version is written before the deploy can still be refused, and a rollback leaves no activation time.
- Each activation gets a **deployment ID that is never reused**, and cache keys contain it. Version numbers
  are not enough: deleting a project clears its version counter and frees its name, so the next owner's
  version 1 would match the old owner's cached files.
- Deploy and rollback then need no purge. Deleting a project removes its table entry, cached files and
  compressed copies before its name can be claimed again.
- No entry means no static answer from the proxy. Suspended, deleted and needs-redeploy projects have no
  entry and take today's path.
- An entry withdrawn for an activation or a needed redeploy leaves its ID in the store, serving nothing. The
  access map is bound to it (Part B, "When the map changes").
- Pruning an old version while a file is being sent is safe: the open file stays readable.

### Opening tenant files on the host

This is the new security boundary. Today a malicious tree is read inside the tenant's own VM; now a host
process with far more access opens it. A raw `POST /deploy` upload can contain symlinks with any target.

- `_sites.json` and `_routes.json` are **tenant input**, because the same upload can supply them. A site named
  `/../../victim/…` would otherwise point the site's directory at another tenant. Accept a name only if it is
  one plain path component, and limit file size and entry counts. On any doubt, use the VM.
- Open the deployment's directory from the version table, then the site's directory beneath it, then each
  file beneath that. Use `openat2` every time, with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
  RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV`, plus `O_NONBLOCK`.
  Then `fstat` the open file: regular files only. No path is checked and then reopened.
- At the staged root, refuse any first component starting with `_`. Those are platform files, and
  `_servers/*.json` holds environment values from the build. (Project secrets are added only to the
  per-VM image, not to this tree.)
- Site files are opaque bytes; nothing parses them.
- `x-jkbase-site` stays proxy-only. The proxy picks the site from the domain table.

### Reading without stalling

- Stream in chunks; never hold a whole large file.
- Keep small, popular files in a **bounded memory cache**, with a limit per project so one tenant cannot push
  out the rest. This is what protects visitors from builds: builds are already capped at 60 MiB/s and 120
  operations a second (`build-io-priority-design.md`), but the hard disks still queue, and the kernel's own
  file cache can be emptied by a build.
- Limit concurrent file reads, in total and per project. Use a separate thread pool, so a slow disk cannot
  hold up API or proxy work. **Built (card 1d):** `jkbase-proxy/src/edge/{limits,pool,read}.rs`.
  - A permit per response body, server-wide and per project, held until the body is dropped. Past a
    limit, the VM answers (a correct answer), after a wake if it sleeps.
  - The edge's own pool takes projects in turn, and each project has at most a few opens and reads
    queued on it, so one tenant's backlog never queues ahead of another's.
  - Host reads are under no VM's `io.max`, so what the disk reads for a project is charged to a
    per-project budget (`--static-edge-read-mibps`, `--static-edge-read-iops`; 32 MiB/s and 128 a second
    by default). Charges are measured, not guessed, in one place (`edge/disk.rs`): every disk read for
    a project runs inside one function that reads the kernel's per-thread I/O accounting (`ru_inblock`)
    around it and debits the difference in the same synchronous step, so a visitor who disconnects
    can't leave a read unpaid. It is the only way to a tenant's bytes: the hosting root's descriptor
    and every tenant file read only against a token that function lends for the call, so a new path
    can't forget to pay. Every pool job runs inside it. Without that accounting the edge refuses to
    start with a budget set. Cached bytes are free and stay on the runtime thread: `cachestat(2)` (no
    I/O) says whether the page cache holds the whole chunk, and only then is it copied with
    `preadv2(RWF_NOWAIT)` (a bare `RWF_NOWAIT` probe starts a disk read on a miss, outside the pool's
    queue depth). A miss goes to the pool, which waits out the project's debt before reading. Debt
    past zero is bounded by the 4 pool jobs that can pass that wait at once (about 1 MiB). A project
    over its budget waits, cached reads included; nobody else does. Compare-mode reads go through the
    same limits.
  - A body has one chunk in memory at a time, held until it is sent. Beyond 16 KiB each, all chunks share
    128 MiB and one project gets at most 16 MiB of it, less as it fills (`edge/room.rs`).
  - A visitor who keeps an answer waiting must take 64 KiB a minute, or the connection is closed
    (`edge/visitor.rs`). So a paused download ends; the browser resumes it with a range.
  - Downloads of a project that goes over its bandwidth cap end within a minute, those of a deleted project at
    their next chunk. A deploy lets running downloads finish with the old version: the new one's bytes would spoil the file.
  - `tools/edge-flood.sh` load-tests this on a loop device capped like a hard disk.
- Large files still come from the hard disks on a cache miss. Part B is what takes that load away.

### Compression

- Compress once per content, after the deploy goes live, as a low-priority host job in the ops cgroup.
  Until it finishes, visitors get the uncompressed file. A deploy never waits for it.
- Store results by the SHA-256 of the original, so an unchanged file is not compressed again.
  Keep them per project: sharing across tenants would reveal whether another tenant has the same file.
- Limit the stored copies per project and delete a copy once no kept version uses it. Count only the live
  version's copies as storage, since older versions aren't counted today, and drop copies rather than refuse a
  tenant's upload because of them.
- Brotli and gzip, for text, `.wasm`, `.json`, `.svg` and similar. Skip files that don't shrink. Limit CPU
  time, memory and file size per project, so a deploy cannot buy unlimited work.
- The compressor handles hostile bytes, so it runs as a child process with no network and a memory limit.
- Send `Vary: Accept-Encoding` and a separate `ETag` per encoding. Ranges use the uncompressed file, and
  `If-Range` must be honoured (nothing handles it today). Otherwise a resumed download could join a
  compressed first half to an uncompressed second half.

On the Overboard card's figures, Playweft's engine drops from 37.8 MB to 9.1 MB with Brotli.

**Built:** `jkbase-proxy/src/edge/copies/`, the layout on disk in `jkbase-common/src/static_copies.rs`, the
choice by `Accept-Encoding` in `jkbase-routing/src/encoding.rs`. What the points above left open:

- **Where:** `hosting/<project>/compressed/`, so whatever deletes the project deletes them, an older server
  too. Beside the copies there is an index per version: the hash of each file's path and content, and the
  sizes of its copies. An index names the folder it was made for (inode and change time) and carries a
  checksum, a copy must have the size its index says; anything else is as if there were none. So nothing is
  synced to disk, which the hard disks would feel.
- **Who:** one thread, one file at a time, for the projects the edge serves (not those only compared).
  Accounts take turns of 30 s, and an account's projects within them. A running server finds existing deployments the same way as new ones.
- **Limits:** files from 1 KiB to 128 MiB; per version the 4,000 largest and 1 GiB; 20 minutes of
  CPU a day per project and an hour per account, which deleting projects doesn't give back; per run 5 minutes of CPU and 1 GiB of memory. A copy must save a tenth. None are made while the
  host's disk has less than 15 % free. Copies of versions no longer live: 2 GiB a project.
- **Storage:** the live version's copies are billed, but no quota check counts them. They are made only as far
  as the project has room, and dropped (looked at every 10 minutes) when it needs that room itself.
- **Disk priority:** the lowest CPU priority, but not the idle I/O class: making and removing files in that
  class makes everybody's commits wait (`jkbase_pace::priority`). The ops cgroup's `io.max` is the brake on the child, which reads and writes the files; the thread itself only
  lists folders and moves files.
- **Off the edge:** a project the edge no longer serves, or compresses, gets no new copies. Those there are
  stay for its return, and still go with their version or when the project needs the room.
- **304:** a visitor who still has the uncompressed file is told to keep it, even if they accept a copy.
- **The child** has the original as stdin and the copy as stdout, and nothing else: its own user, no network,
  and a seccomp list of calls without `open` or `socket`. It reads each copy back and compares the hash.
- **Compressed answers have no `Last-Modified` and no `Accept-Ranges`.** The agent and the edge can both answer
  for a project, and a date is the same for every encoding: with one, `If-Range` could join two.
- **Brotli's level** is 11 up to 64 MiB and 9 above. Its best level takes about ten times as long.

### Headers

- `ETag` is the content hash, with the encoding added for a copy (**built**, with compression). Until the hash
  is known, and for files that get no copies (those are never read through just for a hash, as the disks are
  busy enough), use deployment ID, size and path. Today's form,
  modification time plus size, is safe only because copying into the VM image resets the time. The host's
  copy keeps the time from the tenant's upload, and a reproducible build repeats it, so browsers would keep an
  old page.
- `Last-Modified` is the activation time, for the same reason. After a rollback, the file's own older time
  would give visitors a wrong 304.
- Long caching misses a common case. `is_fingerprinted` only recognises hexadecimal hashes, but Vite's
  default names look like `index-mHonsunU.js`, so they get one hour. Guessing at such names would risk
  pinning a hand-named file for a year, so a site should declare it. Use the planned header settings (card
  `cmr2j82ne00l3k4f31g1sivl7`), which also brings COOP/COEP.

- A site's own headers (`[sites.<name>.headers]`, `[hosting.headers]`; README, "Response headers") travel
  in `_sites.json` and are checked and matched by `jkbase_routing::headers` for the VM and the edge alike,
  and the compare mode compares them. Caching headers are refused there; declaring long caching is still to
  come. `[hosting]` has no site folder, so its headers sit in a `default` entry whose folder is missing:
  `Tables::retain_sites` gives them to the deployment root. An agent older than this drops that entry
  and sends no headers.

### Metering, quota and waking

- Count the bytes sent, after compression, per project, and add them to the same monthly bandwidth total.
  The existing total also includes bytes going in, so the page's request bytes are counted too.
- A project over its cap gets the same 402 it gets today, from the proxy.
- Count `storage.` downloads too, except those from the platform's own VMs, which already cross the VM's
  network device and would count twice. They count against the bandwidth quota (decided 2026-12-17). As this is
  a change for tenants, each project sees its number for one month before it is enforced, so no one is cut off
  without warning. **Built: counted and shown, not enforced.**
  - The proxy counts, as it sends: `crates/jkbase-proxy/src/storage.rs`. A download broken off counts for
    what was sent (and at most what was still buffered).
  - Counted: the answers to every `GET` and `HEAD` made with a valid key, signed link or console session:
    files, ranges, listings, and refusals such as a 404, as at the files address, head and body. Not counted:
    uploads and other changes, requests without valid credentials (anyone could run up the figure), and
    failures of our own (5xx).
  - Our own VMs are told by the address of the connection itself, which nobody outside the bridge can take
    on and no VM can swap for another's, never by a header. A build's downloads do count: they come through
    the host's egress proxy, and a build VM's network device isn't metered.
  - It is a figure of its own (`storage_download_bytes`) in the usage records, the API, `jkbase usage` and the
    console. `MonthToDate::bandwidth_bytes`, what the cap is held against, leaves it out; enforcing means
    adding it there.
- A static-only project no longer needs waking at all. Later, it may not need a VM.
- For a project that also has servers, an HTML page starts the wake in the background while the proxy
  answers, since the page's first call to the app follows. Other files don't, nor do error pages; a page still
  good in the visitor's cache (304) does. The existing wake limits apply, and one such wake runs per project at a
  time. **Built:** `edge/sleeping.rs`. Having servers means a `[routes]` entry: functions reached only at
  `/functions/<name>` don't start it, so the first call to one waits for the whole wake.
- A request the proxy serves keeps a **running** VM awake, as it does today, so a VM doesn't go to sleep under
  someone using the site.

### Rollout

1. **Compare mode:** for a sample of requests to a running VM, the VM answers and the proxy works out its own
   answer. Differences in status, headers or content hash are logged, apart from the headers changed on purpose
   (`ETag`, `Last-Modified`, encoding).
2. On for Joe's own projects, then for everyone, behind a server flag. Off restores today's path.
   Switched while the server runs, per project or for all: `static-edge-rollout.md`.

Production carries a hotfix of an older version, and `main` also holds mail work that isn't deployed. So the
deploy that ships Part A ships that too, and needs Joe's yes.

## Part B: public files and the CDN

### What a tenant writes

Putting files on the CDN takes three steps: put the files in a bucket, mark where they are public, and switch
the CDN on. Two settings in `jkbase.toml` do the last two. What they open opens at the deploy's commit point, never
earlier, and a refused deploy changes nothing (what a deploy closes, it closes a little sooner: "When the map
changes"):

```toml
# Public files: keys under these prefixes may be read by anyone, unless a deeper prefix says otherwise.
# Everything else stays private. See "Who may read a stored file".
[storage.public]
pw-assets = ["releases/"]

# Signed files: readable only through a link that jkbase signs and that expires. See "Signed files".
[storage.signed]
pw-assets = ["drafts/"]

# Optional: put the public files behind a CDN. Without this block they are served by jkbase directly.
[cdn]
enabled = true
domain = "assets.playweft.com"   # optional; the default is playweft.files.jkbase.app
```

A file at `releases/game-1/engine.wasm` in bucket `pw-assets` is then at
`https://playweft.files.jkbase.app/pw-assets/releases/game-1/engine.wasm`. That address stays the same with or
without the CDN, so switching it on or off needs no change in the app. The CDN starts working once the project
has a CDN budget (see "Paying for CDN traffic"). Until then, jkbase keeps serving the files itself.

### How files get into the bucket

Any of three ways, and they can be mixed. Every one counts against the storage quota, as uploads do today.

1. **With the deploy**, for files that sit in the project folder, such as a game's prebuilt assets:

   ```toml
   [[storage.upload]]
   from = "games/"                  # folder in the project, as deployed
   to = "pw-assets/releases/"       # bucket and prefix
   ```

   - **The copy only adds files; it never replaces or deletes one.** A file whose name already exists in the
     bucket with the same content is skipped. One with the same name and different content refuses the
     deploy, before anything changes: to change a file, give it a new name. Files should therefore carry a
     content hash in their name, which also lets browsers and the CDN keep them forever. So the copy can
     never change what visitors already get, and never overwrite a file an app or the CLI stored.
   - **"Only if absent" is checked when the write commits,** in the same index transaction, not before it.
     The object store has a create-only write for it (S3's `If-None-Match: *`). An app writing the same
     name during the copy then wins, and the deploy is refused. "Same content" means the same SHA-256 of the
     whole file. The store records it on every write, always worked out from the bytes it stored. For a
     multipart upload that takes reading the parts back, since their hashes don't add up to the whole's: it
     happens in the background after the upload completes, so for a while the object has none. Such an object,
     and one stored before the field existed, gets hashed when a deploy first compares it
     (`ObjectStore::object_sha256`). Sizes are compared first, so that a different file is never read for it.
   - **Going back to an older server is safe.** The hash is an optional field of the object's index row, which
     an older server ignores. A row it rewrites loses the hash, so a hash never outlives its content.
   - **It runs before the switch-over, inside the deploy,** under the project's deploy lock, with the bytes
     reserved in the storage quota first. If they don't fit, the deploy is refused before anything is written.
     So the new page never asks for a file that isn't there yet, and a restart needs no catch-up: the deploy
     simply didn't happen.
   - A deploy refused after the copy, or cut short by a restart, leaves its new files in the bucket. Nothing
     links to them, and they count as storage until removed. jkbase doesn't delete them itself, because it
     can't tell them apart from a file an app wrote under the same name meanwhile. The deploy output lists
     them, and `jkbase storage rm` removes them. Old files are removed the same way.
   - Each deployment records the names its copy used, including names it skipped because they were already
     there. `jkbase storage rm` warns before removing a file that the live version, or a version that can be
     rolled back to, uses. It checks and deletes under the project's deploy lock, so a deploy can't start using the
     file in between. A list of leftovers can go stale when a later deploy ships the same file.
   - The source is the deploy's own upload, on the host, so this works for `jkbase deploy` and for git-push
     deploys alike. It writes through the object-store service, into the project's own buckets only, and only
     under `to`. It refuses symlinks and anything outside the folder, as Part A's file opening does. These
     files don't go into the VM.
2. **With the CLI**, by hand or from CI: `jkbase storage cp ./games pw-assets/releases/`, plus `ls` and `rm`.
   These commands are new. The CLI has no file commands today, only the console and the S3 API.
3. **From the app**, at run time, with the S3 API and an access key, as Playweft's store server does today.

A static site's own build output, such as Playweft's engine, isn't in this list. Part A serves it, compressed,
from jkbase. Only buckets go on the CDN, never site files (decided 2026-12-17). To put a site's
large file there, build it into a bucket through ways 1 or 2 and load it from the files address.

The CLI shows the result: `jkbase storage public` lists the public prefixes and their addresses, and
`jkbase cdn` shows whether the CDN is on, its usage this month and the budget.

### Who may read a stored file

Many paths reach the same stored file, and a check that one of them forgets is a leak. So one place decides
how each stored key may be read: the project's **access map**. Every path that serves a stored file asks it, and
none keeps a list of its own.

- The map takes a bucket and prefix to **exactly one class**: `public`, `signed`, `site <name>` or `private`. A
  deploy builds it from `[storage.public]`, `[storage.signed]`, `[storage.private]` and the bucket of every
  bucket-served site (Part D). A prefix named twice, anywhere in these, refuses the deploy. So does a public or
  signed prefix that overlaps a `[storage.slow]` one in the same bucket, even with a private hole around the slow
  files: slow files are never read by strangers.
- A key's class is the class of the **longest** prefix that matches it, as the deeper route wins in Part A. With
  no match it is private. So every key has one class, and nesting is safe: with `releases/` public and
  `releases/beta/` signed, `releases/beta/x` is signed and nothing else. `[storage.private]` makes holes, so
  `[""]` public with `drafts/` private keeps drafts private.
- Buckets are looked up only in the project's own object-store root, so one project can never publish another's
  bucket. A prefix ends in `/`; the whole bucket is `""`, written out. The match is made on the exact key the
  store will look up, after decoding.

Each anonymous path serves **one class only**, and answers any other key as a missing one:

| Path | Serves |
|---|---|
| The files address, `<project>.files.jkbase.app`, and its CDN zone | `public` |
| The signed address, `<project>.signed.jkbase.app`, and its CDN zone | `signed`, with a valid link |
| A bucket-served site (Part D) | `site <that name>`. Anything else goes to its `fallback` server |

**Each of them also refuses a file whose own storage class is slow,** whatever the map says. A file already in the
slow tier stays there after its prefix leaves `[storage.slow]`, so a later deploy may make that prefix public
while slow files still sit under it. The overlap check at the deploy can't see those.

A tenant domain for an address serves the same class as the address. Switching the CDN on or off changes which
machine answers an address, never which class it serves, so it can't open or close a key.

Every other path acts with the owner's authority, and the map doesn't limit it: SigV4 and presigned requests to
`storage.`, the deploy copy, and Part C's send-object, which only the project's own VM can ask for. The map
decides only what strangers may read. A new path must be one of the two kinds: it serves exactly one class and
asks the map on every request, or it needs the owner's authority.

**When the map changes.** A deploy widens it at its commit point, never earlier. It narrows it before the
switch-over, up to about 80 seconds before the commit point:

- **Staging.** Before anything moves, the new version's map is stored beside the one in force. From then on, a key
  has a class only if both maps give it, whether the project is still on the old version or already on the new one.
  If the map can't be stored, the deploy is refused. Narrowing can't wait for the version to move: the files on
  disk and the version number change one after the other, and a crash between them would leave the old, wider map
  over the new version.
- **Commit point.** The new map alone comes into force, in the same write that records the deployment the project
  now serves. Both are written or neither.
- So a crash anywhere, or any failed write, leaves the narrower of the two until the next deploy. It can close a
  file for longer than needed, never leave one open that the new version closes.
- A refused deploy puts the old map back, last of all: after the old version, and after the old slow set. A file
  is never slow and public at once. Until then the map may have been narrower, never wider.
- A schema push brings no map of its own and carries over the one in force, the narrower of the two included.

**The map is bound to the deployment that set it, not only to a version number.** An older server knows nothing of
the map. It could deploy a version that closes files, then roll back to the one the map was made for, and the
number alone would look right again. So the map names the never-reused deployment ID (Part A) of its activation,
and is in force only while that ID is the one stored for the project. An older server's deploy or rollback
replaces the ID, and one that it doesn't finish removes it. Every key is then private until the project is deployed
again. An older server that only ran, slept and woke the project changes nothing. This holds for servers that
know the ID: those from before 2026-12-17 (#191) never touch it. After going back that far, deploy every project
with public or signed files again.

While an activation is under way, or the project needs a redeploy, the project serves no deployment but its ID stays
stored as withdrawn, so the map holds. If an older server starts in that state, it deletes the ID, and the map ends.

The map in force is stored on its own, not read from the live version. It is bound to the project, so a project
that takes a deleted one's name starts with everything private. **It is cleared when the control store is restored
on a new machine:** the restored copy may hold an older, wider map, and every project must be deployed again there
anyway, which sets it.

The deploy copy runs before the switch-over, under the map still in force, so it refuses to write any key
whose class is wider now than under the new map (for example, public now and signed after the deploy). Such a
deploy fails with a message: deploy the narrower map first, then the files.

**A rollback can narrow the map, never widen it.** After a rollback, a key keeps its class only if the map in
force **right now** and the older version's map both give it that class. Otherwise it becomes private. The
older map is used only to take classes away, and a version without one gives no key a class. Repeated rollbacks
can therefore never bring back a class removed in between, and a key can never move from signed to public. So
rolling back undoes an accidental publish, but rolling back to a version that published a whole bucket doesn't
also publish private files uploaded since. To widen again, deploy.

**A key that changes class** is purged, by prefix, from the CDN zone of its old class, and dropped from the
memory cache (Parts A and D). Its old address stops answering at once, since each request asks the map. Until
the purge lands, the edge may still serve its copy, as with any un-publish.

### Public files

- Only single-object GET and HEAD, never listing, and only for keys the access map calls public.
- Any other key answers 404, the same as a missing key, so the files address can't reveal which other keys
  exist. Requests with a query string are refused, so it can't be used to dodge caches.
- Requests are rate-limited per project, and 404s count toward that limit. A flood of random names costs
  almost no bytes, so neither budget would stop it.
- **The address is under `jkbase.app`:** `<project>.files.jkbase.app`, covered by one wildcard certificate,
  `*.files.jkbase.app`, issued the way wildcard domains already are. No new domain is needed. `files` joins the
  reserved names (`RESERVED_LABELS` in `jkbase-control/src/store/domains.rs`), so no project can take
  `files.jkbase.app`; on 2026-12-17 nothing used it. Tenants' sites
  already publish HTML under `jkbase.app`, so a files subdomain adds no new kind of exposure.
- **A tenant's own domain** works as it does for sites: the owner adds a record, jkbase checks it, and only then
  serves it. Without the CDN it points at jkbase; with it, at the project's CDN zone, which gets its own
  certificate for that name.
- One hostname per project keeps projects apart in the browser.
- Every file there is sent with `Content-Security-Policy: sandbox` and `X-Content-Type-Options: nosniff`. An
  uploaded HTML or SVG file then can't run script under `jkbase.app` or set cookies for it. Pages belong on the
  project's site; the files host serves only data. The CDN zone must pass these headers through unchanged, and
  sets them itself as well, so they hold even if origin is misconfigured.
- The owner sets `Cache-Control` per object, as the store already supports. Without one, use a short lifetime.
- Files are streamed by the host. No VM is involved. Byte counting, quota and the read limits from Part A apply,
  in an instance of their own. Lookups run on 4 threads apart, charged to the project's disk budget, because
  strangers choose the keys. Numbers and what a launch needs: `files-address.md`.
- `Access-Control-Allow-Origin: *`, no credentials, and `Cross-Origin-Resource-Policy: cross-origin`, so a
  game on another host, including a COEP one, can load them.

This is useful without any CDN: the links are stable, so browsers can cache them.

### Signed files

For files that only some visitors may fetch: paid downloads, games for logged-in players, builds for testers.
The app decides who may have a file, asks jkbase for a link, and hands that link to the visitor. The visitor then
fetches the bytes from jkbase or the CDN, never through the app.

**Their own address.** Signed files are served only at `<project>.signed.jkbase.app` (or a tenant subdomain set
for them), never at the public files address. With the CDN, they get **their own zone**, apart from the public
one. Token checking is a setting for a whole zone, so one zone can't check links on signed files and leave public
files open. `signed` joins the reserved names, and one more wildcard certificate covers `*.signed.jkbase.app`.

**Which keys are signed.** Those the access map calls signed, and only those. `[storage.signed]` lists prefixes
as `[storage.public]` does. A signed key is never also public or part of a site, whatever else the project
lists, because a key has one class.

**One link format, checked the same way everywhere.**
- A link is the file's address plus two query parameters: an expiry, and an HMAC-SHA256 over the path and the
  expiry. The signed path is the exact path as sent, and the link API only signs keys whose path needs no
  normalising: no `.` or `..` segments, no `//`, and no encoded `/`, `\` or `%`. The signed address refuses any
  request with these, so the edge and origin can't read one link as two different keys. The signed address
  accepts exactly those two parameters and refuses any other; the public address still refuses all query
  strings. So the signature travels in the query string only where query strings are allowed.
- A valid link is not enough on its own: the signed address also asks the map on every request, so a link to a
  key that has left the signed class stops working at once.
- **The signed text must be unambiguous.** Bunny's joins path, expiry and extra parameters with no separator, and
  a real zone accepted a link with a digit moved from the path to the expiry. So a visitor could turn a link to
  `build-12` into a link to `build-1` that never expires. A key ending in a digit can't be signed: the link API
  refuses it and the signed address answers 404 for it, so the edge never caches one. Digits can then move in
  neither direction. Origin also refuses any expiry more than 7 days ahead, but a cache hit never asks origin, and
  the edge accepted ten years: only the link API limits those.
- The format is the CDN provider's own (Bunny's token authentication, its HMAC-SHA256 method), so the CDN edge
  can check it. The signature is `HS256-` and the unpadded base64url of HMAC-SHA256(key, path + expiry + sorted
  extra `name=value`). The edge also accepts Bunny's older MD5 and plain SHA-256 formats and can't be told not to.
  That is harmless while only we hold the key, and we never hand out such a link. jkbase's own origin checks the same format with the same key, so a link works whether or not
  the CDN is on, and through any switch between them.
- **The key is per project.** It is made when the project is made and destroyed when it is deleted, so a later
  project with the same name never accepts an old link. It never leaves the host and never reaches a VM. When
  the CDN is switched on, jkbase sets the zone's token key to it. It is 32 hex characters: Bunny refuses 40 or
  more.
  It stays the project's key after switch-off, so links keep working.
- The link API is a new object-store call that only a key for that bucket may make. It refuses any key the
  access map doesn't call signed. The lifetime is capped at 7 days, and defaults to 1 hour.

**Origin with the CDN on.** A fetch from the signed zone carries that zone's origin secret, and origin answers it
only for signed keys. Origin serves that zone only once jkbase has read the zone's settings back from the
provider and seen token checking on; it reads them again daily, and stops serving the zone if they have changed.
A visitor reaching origin directly needs a valid link, as without the CDN.

**Caching.** Toward browsers, signed files get `Cache-Control: private`. Toward the CDN, origin sends a header
the zone uses for its own cache time (Bunny ignores `CDN-Cache-Control` and follows `s-maxage`, not tried beside `private`), so the edge still caches.
The signature and expiry are not in the cache key (measured), so every visitor's link hits the same cached copy.

**Limits, said plainly to tenants:**
- Anyone holding a link can share it until it expires. Short lifetimes are the defence. Binding a link to the
  visitor's IP is optional, as mobile visitors change addresses.
- A link names the key, not its content. Overwriting the file changes what the link fetches; name files by
  content hash where that matters.
- Deleting a file, or moving it out of the signed class, purges it from the CDN and ends its links.
- `jkbase storage rotate-signing-key` ends every link at once.
- Signed files pass through the CDN company unencrypted, as public files do.

Bytes are counted as for public files: by us without the CDN, against the CDN budget with it.

### Switching the CDN on

- jkbase takes a zone for the project from its pool ("Zones and the server's key"), with our files host as its
  origin. Zone names are random, which makes them hard to guess but not secret: a tenant domain's CNAME shows its zone's name to anyone. It then repoints the project's name
  under `files.jkbase.app` to the zone, a single DNS record in the zone jkbase already manages.
- **Tenant domains on the CDN must be subdomains,** such as `assets.playweft.com`, with a CNAME record to the
  zone. Bare domains are refused (decided 2026-12-17). They would need CNAME flattening, which hides the
  zone's name in public DNS, so jkbase couldn't check what the record points at.
- A tenant domain is repointed by the tenant. `jkbase cdn` shows the target and waits until the record is right.
- Switching off points the name back at jkbase, and visitors may see the provider's error until DNS catches up.
  Running out of budget does not switch it back by itself (see "Paying for CDN traffic").
- A rollback doesn't change CDN settings, just as it can't widen public prefixes. Only a deploy switches the
  CDN on or off. Otherwise rolling back past the version that added `[cdn]` would delete the zone, and the
  tenant would have to change their CNAME again.
- **Order on teardown** (switching off, project delete, abuse takedown): first point the DNS name back at jkbase
  or delete the record; only then take the hostname off the zone and park or delete it. A record left pointing at a deleted zone is how subdomains
  get taken over.
- **A tenant domain's zone is kept, disabled, while their record still points at it.** We can't delete their
  record, and a deleted zone's name could be registered by someone else, who would then serve pages on the
  tenant's domain. The hostname stays attached to the disabled zone, so no one else can attach it. jkbase
  checks the record daily and deletes the zone only once the name has a record that points elsewhere, or none
  at all. A disabled zone serves nothing, and the provider charges no fee per zone. Until it is deleted, a new
  project may be unable to take that domain onto its own CDN zone. That blocks it, but exposes nothing. The domain is removed from jkbase's routing at once, and the
  owner is told to delete the record.

### The CDN

- **Opt-in per project.** Only the files address goes through it. Sites, APIs and logins never do.
- **One CDN zone per project**, taken from a pool and never given to a second project. A shared cache between tenants then
  doesn't exist, traffic is reported per project, and one project can be cut off alone.
- The origin request carries a secret header, one per zone, so origin can tell a CDN fetch from a visitor and
  which project's zone sent it, whatever `Host` says. CDN fetches don't count against the project's bandwidth
  quota (see "Paying for CDN traffic").
- **Origin Shield is required,** and the zone strips query strings before caching or forwarding, since origin
  refuses them.
  Otherwise each new query string, or each purge, would pull the whole file from us again across many
  locations.
- No cookies in either direction, only GET and HEAD, and errors aren't cached. Origin sends
  `private, no-store` on anything that isn't a public or signed file.
- Overwriting or deleting a file, or changing its class, purges it. A project delete or an abuse takedown removes the
  zone. **The provider guarantees no time for a purge**, so the zone is told, with `s-maxage`, to keep any file for at most five minutes
  before it asks again. Its two layers add up, so a missed purge leaves a deleted file up for ten minutes at most. Files named by content hash never need a purge for being overwritten. Nothing can recall a copy already in a browser.
- A `CdnProvider` trait (read, configure, set cap, block, hostnames, purge, usage; no create or delete) keeps the provider swappable. With
  none configured, the files address is served by us directly.
- The provider key can empty and reconfigure every zone of the pool, so it stays on the host and never reaches a VM. Card
  `cmxqd7xyp0005k8f47cr68lwx` comes first.

### Provider

List prices, read on the providers' own pages on 2026-12-17:

| | Price per GB | Fit |
|---|---|---|
| **Bunny, standard** | $0.01 North America and Europe, $0.03 Asia and Oceania, $0.045 South America, $0.06 Middle East and Africa | **Recommended.** No request fees, $1 monthly minimum, monthly cap per zone, purge by address, prefix or tag |
| **Bunny, volume** | $0.005 for the first 500 TB | 10 locations rather than 119. Worth testing for big game files |
| **Cloudflare** | Not stated on the pages read | Below Enterprise, its terms allow it to limit accounts serving video or a disproportionate share of large files. That is exactly this use |
| **CloudFront** | 1 TB a month free, then $0.085 in North America and Europe | Workable, at 8.5 times Bunny's price |

At Bunny's North America and Europe price, a 143 MB first visit costs about $0.0014, so 10,000 first visits
(1.43 TB) cost about $14. 100 GiB costs about $1, or about $6.44 if every visitor were in the dearest region.

**Zones and the server's key.** The provider account is shared with other projects of the platform's owner (decided
2026-12-29), and a provider key that may create zones has rights over every zone in the account. So the server doesn't
create zones:

- An operator script, run off the server, creates empty zones with random names, sets each one's monthly cap, reads
  it back, and makes a server key limited to exactly those zone ids, without the right to create or delete. A stolen
  server key can then misuse the pool's zones, but can't reach another project's zones or make new ones.
- The server acts only on zone ids recorded as its own, never on a zone it found by name. It reads the cap back again
  before it attaches a hostname. No zone gets traffic before its cap is confirmed.
- A key can't be changed and must expire, so filling the pool and renewing the key are one job. An alarm says when
  the pool or the key's life runs low.
- With the pool empty, switching the CDN on is refused with a message. The files address goes on answering from our
  host.
- A zone taken back is parked: hostname off, every request blocked, the cap at its lowest (0 means unlimited),
  cache purged. It never goes to another project, as its usage this month and its token key are the old project's.
  The operator deletes parked zones.
- Bunny has no API call that disables a zone. Wherever this design says "disabled", the zone blocks every request
  by a rule.
- Measured on real zones: a key limited to zone ids makes every call the server needs, and gets 403 for the whole
  account's statistics. How many ids one key takes is not stated; to be checked before the pool grows.

An unpaid balance or a suspension stops every zone in the account, other projects' included. `tools/cdn-zones.py check`
is the balance alarm, run with an operator's key (`cdn-operations.md`).

There is no separate trial (decided 2026-12-28): the provider code is the permanent one, and each question below is
settled with it on real zones as its part is built. Until then the code makes the safe assumption.

Measured on real zones, 2026-12-28:

- Query strings are in the cache key unless the zone ignores them (`IgnoreQueryStrings`), which ours always do. A
  signed zone refuses any extra parameter that isn't signed.
- The zone's token key can be set through the API.
- `Cache-Control: no-cache` is honoured.
- A range request for a file not in the cache gets the whole file with 200; for one in the cache, 206.
- PUT and DELETE reach origin by default. A rule blocking everything but GET and HEAD answers 403.
- A certificate can be uploaded before DNS points at the zone and is served within 10 seconds, so nobody meets a
  wrong one at switch-on.
- A cap given in the call that creates the zone holds from the start.
- **The monthly cap cuts off late:** 17 minutes after it was passed, measured once. Then the zone answers 403 and reads
  `Enabled: false`. The zone's own usage counter reads 0 until then. `/statistics` was complete 63 seconds after a small
  burst (one test), but only without `hourly`, which leaves its total at 0. So the server polls that and blocks the zone
  itself; the cap is the backstop.
- `private, no-store` is honoured, and nothing is kept of a download that broke off. `s-maxage` bounds the edge's copy and leaves the browser's alone;
  `CDN-Cache-Control` is ignored.
- Bunny counts more than the bodies: about 11% for files of 5 KB. Budgets go by its figure.
- Raising the cap brings a zone stopped by it back within 5 seconds, cache kept. Lowering the cap below the use on record stops
  a zone within 20 seconds. A cap of 1 byte is accepted and stops a zone at once, if anything was sent this month.
- The block rule works within 5 seconds; lifting it takes up to 7, cache kept.
- Purging a file or the whole zone works while it is blocked.
- All 68 settings, taken in one call, and the three rules read back exactly as sent.
- Purges are limited for the whole account: by address or tag 5 a second, by prefix or whole zone one in 2 seconds.

Still to settle:

- Whether the edge keeps a file the browser gets as `private`, and whether `.wasm` arrives with Brotli intact.
- Whether the cap resets on the 1st, and whether a purge reaches a zone the provider has stopped (one we blocked: yes).
- How files of several hundred MB behave on a cache miss.
- Whether the terms allow reselling to our tenants and distributing games. Not found in the docs.
- Account limits: 500 zones and 10 hostnames per zone by default, raised on request.

### Paying for CDN traffic

Decided by Joe, 2026-12-17: **CDN traffic is billed separately**, not taken from the project's bandwidth quota.
The quota keeps covering what our host sends. jkbase has no billing system yet, so this design records and caps
usage. Charging for it is left to whatever billing comes later.

- **A CDN budget per project:** a monthly limit in GB, apart from the bandwidth quota. It starts at zero, so the
  CDN can't be switched on until a budget is set. Until billing exists, only the platform admin sets it;
  otherwise an owner could run up the provider's bill without limit.
- **Metering:** poll each zone's usage and record it per project and month, by region if the provider reports
  that, because prices differ about sixfold between regions. Keep the records as long as billing needs them.
- **The zone's own monthly cap** is the backstop if polling fails. It is what the budget leaves for the zone: the
  budget less what the zone fetched from us. It is set again when the budget changes, and as fetches add up.
  It cuts off late, so a budget is no hard limit: jkbase blocks the zone itself from the usage figures, and what is
  sent until either happens is billed. `cdn-operations.md`, "Past the budget", has the amounts.
- **Warnings** at 50, 80 and 95% of the budget, and when it ends within 24, 6 or 1 hours at the
  latest speed; once each per month and again after a raise, as a cut-off during a
  launch is an outage. jkbase has no way to message owners yet: they stand in the console, the CLI and the API.
- **A raise is one admin call,** in force at the zone when it returns, with no purge and no pause.
- **A disabled zone keeps no cache,** as classes may have changed while it was off: before it is enabled again, its
  whole cache is purged. One exception: a zone stopped only by its budget goes on receiving its purges, so it keeps its cache
  if every one of them was confirmed.
- **When the budget runs out,** the zone is disabled. The address can be pointed back at jkbase, but only
  explicitly, after which the bytes count against the bandwidth quota. It never happens silently.
- **Origin fetches** (the CDN filling its cache from us) are counted by origin, per zone, and **count against
  the CDN budget** too. That stops anyone draining our uplink with requests that each cost almost nothing at
  the edge, such as one-byte ranges that force a whole-file fetch, or a tenant overwriting a large file in a
  loop.
- **Shown to the owner:** usage this month, the budget, and an estimated cost at list price.

### What Playweft would change

- Publish a released game's assets under a public prefix and load them by stable address. Drafts move to a
  signed prefix: `pw-store` asks jkbase for a link instead of presigning its own, so testers get them from the
  CDN too.
- Optionally move the engine there too, through its build's `public_url`.

## Part C: the app decides, the proxy sends

For a file that needs a permission check, or must come from the app's own address with its own headers. The app
answers with no body and a header naming an object, `x-jkbase-send-object: <bucket>/<key>`. The proxy drops
the header and streams that object with the app's other headers.

- **Opt-in per route.** The header is honoured only on responses from a route marked
  `send_object = ["<bucket>/<prefix>/"]` in `jkbase.toml`, and only for keys under those prefixes. On every other
  response it is removed and ignored. Otherwise an app that passes another server's headers through, such as an
  image or CORS proxy, would let a stranger name any private key.
- Only the project's own buckets, resolved by the host from the VM that answered, never from the header.
- It acts with the owner's authority, like a SigV4 request, so it may send a key of any class. The app is the
  permission check.
- The header is removed from every tenant response, so it never reaches a visitor.
- Ranges and conditional requests are handled by the proxy against the object. Bytes are counted once.
- The VM must still be awake to answer, but it no longer carries the file.

Signed files cover most cases where an app checks permission. Build this only when an app also needs the file
to come from its own address with its own headers.

## Part D: sites served from a bucket

Parts A and B miss a whole kind of site: one whose pages an app renders **while it runs**. Ferropress, which the
WordPress sites are moving to, is the first. joeleaver.com routes every path to the ferropress server, which
renders pages when content changes, keeps them on its data volume, and serves them itself. Part A sees no
files from the deploy, so every page view still wakes the VM, and Part B's files address won't serve pages.

### What a tenant writes

```toml
[sites.pages]
bucket = "site/public/"          # bucket and prefix holding the rendered site
fallback = "web"                 # required: the server that answers what the bucket doesn't have

[routes]
"/admin" = { service = "server", name = "web" }
```

- The site mounts like any other site: at `/` here, or at a `prefix`. It is served on the project's own hosts,
  including custom domains such as `joeleaver.com`, so it is a real site: HTML runs as it does today.
- `/blog/hello/` is looked up as `site/public/blog/hello/index.html`. `/feed.xml` is looked up as
  `site/public/feed.xml`, and if that is missing, as `site/public/feed.xml/index.html`, behind a redirect to
  `/feed.xml/`, as the static server does today. A key is decoded once and must stay under the prefix.
- **Found:** the proxy sends it, with the object's own `Content-Type`, `Cache-Control` and `ETag`, compressed
  as in Part A. No VM is involved.
- **Not found,** or a key the access map doesn't give this site: the request goes to the VM, waking it if needed, and the agent hands it to the `fallback`
  server. That server decides what to answer, so drafts, search or a 404 page keep working. The agent never
  reads the bucket: for a bucket site, it sends everything to `fallback`. That is also what happens with the
  feature switched off, or after a rollback to a version without this site, so the site stays up either way.
  This is why `fallback` is required. A deploy whose `fallback` names no server is refused. If that server
  isn't running, the agent answers 503 rather than falling through to static files.
- The site's bucket and prefix are an entry in the access map (Part B), with the class `site pages`. So they
  follow its rules: own root only, the prefix ends in `/` (`site/public/` can't also serve
  `site/public-drafts/`), the class opens files at the commit point, and a rollback can narrow it, never widen
  it. A deeper entry, such as a signed `site/public/members/`, takes those keys out of the site.
- Routes still win by depth, as in Part A: `/admin` goes straight to the server without a bucket lookup.
  Methods other than GET and HEAD, and upgrades, always go to the VM.
- **A page served from the bucket never wakes the VM and doesn't keep it awake.** Part A's background wake for
  HTML pages and its activity stamp don't apply here. Otherwise every reader would wake ferropress, and steady
  traffic would keep it running.
- Everything of the site's class is public, but only on the site's hosts. The files and signed addresses
  never serve it.

### How pages get there

The app writes them through the S3 API with an access key (Part B, way 3), as soon as it renders them. For
ferropress that is ferropress work: a storage backend that writes the rendered output, by URL path, into the
bucket, and deletes pages that are unpublished. Its media can go into a `[storage.public]` prefix in the same
way, and onto the CDN through Part B, at a subdomain such as `cdn.joeleaver.com`. Drafts and previews must never
be written under the served prefix unless a deeper entry makes them private, since the site's class is public. Since readers no longer wake the VM,
ferropress's scheduled posts need a timer that wakes it when one is due, not the next reader.

### Freshness

- The object store runs in the same process as the proxy, so a write or delete clears that page from the memory
  cache at once. Visitors see a new page as soon as the app has written it. Each cache entry carries the
  object's version number, and the clear raises it, so a read that was already in flight can't put the old
  page back.
- Compression runs in the background after each write, keyed by the SHA-256 recorded on write, with the same
  per-project CPU limits as Part A. Until it finishes, the page goes out uncompressed. An app rewriting the
  same page in a loop gets compressed copies only as often as those limits allow.
- `Cache-Control` is the app's choice per object. With none, HTML gets `no-cache`, so browsers check the
  `ETag` each time, and other files get one hour, as sites do today.

### Limits and accounting

- Bytes count against the bandwidth quota, as in Part A. Storage counts as it does for any bucket.
- The concurrent read limits, memory cache limits and request rate limits of Parts A and B apply.
- With the feature off, everything goes to `fallback`, which serves from its own copy as today.

### What it doesn't do

- **Pages on the CDN.** Not planned: CDN for bare domains stays refused (decided 2026-12-17), and Part B
  serves no HTML. Its pages come
  from jkbase directly: no cold start, and the memory cache takes spikes, but not from many locations.
- **Logins.** A page for a signed-in user is the app's to answer. The proxy serves only what is in the bucket,
  the same to everyone, and never looks at cookies.

## What this does not fix

- **Loss of the host.** A CDN may go on serving files it holds, but that isn't a promise.
- **Distance for HTML and APIs.** Those still come from one place.
- **Slow first downloads from hard disks.** The next server should have SSDs.
- **HTTP/1.1.** Adding HTTP/2 at our edge would help pages with many small files. It is separate work,
  because WebSocket upgrades and the database protocol share that listener.
- **A second host.** It will need its own copy of each live tree. The HA arc has to include that.

## Work, in order

| # | Piece | Replaces or uses |
|---|---|---|
| 1 | Shared routing and file rules; version table; proxy serving with compare mode; metering | Makes card `cmv9sks500002k8f2vrg9kms0` (agent streaming) matter only for the fallback |
| 2 | Memory cache, read limits, background wake | |
| 3 | Compression job and content-hash `ETag`. **Built** | Card `cmrcm5ses0003k4f3gkh49x7b` |
| 4 | Header settings per site | Card `cmr2j82ne00l3k4f31g1sivl7` |
| 5 | Count `storage.` downloads: shown for a month, then enforced | **Built:** counting and showing. Enforcing is a separate change |
| 6 | Access map; public and signed files: `[storage.public]`, `[storage.private]`, `[storage.signed]`, `[[storage.upload]]`, CLI `storage cp/ls/rm`, `*.files.jkbase.app`, tenant domains | |
| 7 | `CdnProvider`, zone pool, budgets and usage counting (`cdn-operations.md`); then join them to the files address of 6 | |
| 8 | Send-object header | Only if needed |
| 9 | Bucket-served sites (`[sites.x] bucket`, `fallback`) | After 1, 2 and 6. Needs a ferropress storage backend |

Every piece except 4 touches the tenant boundary, shared resources or quotas, so each of those
gets the adversarial review `CLAUDE.md` asks for.

## Decisions for Joe

| # | Question | Recommendation |
|---|---|---|
| 1 | How is CDN traffic paid for? | **Decided:** billed separately, with its own monthly budget per project. Price and invoicing come with billing |
| 2 | May the CDN company see public files? They pass through it unencrypted | **Decided (2026-12-17):** yes, as it is opt-in and public files only |
| 3 | Which domain for public files? | No new domain (Joe's preference): `<project>.files.jkbase.app`, or the tenant's own |
| 4 | Count storage downloads against the quota? | **Decided (2026-12-17):** yes. Shown for one month, then enforced |
| 5 | How does DevelUp store and send game files? | **Decided (2026-12-17):** DevelUp's choice; a public CDN bucket is one option. Part C waits for an app that needs it |
| 6 | May the CDN carry private files through signed links? | **Decided (2026-12-17):** yes, under `[storage.signed]` |

## Sources

[Bunny pricing](https://bunny.net/pricing/cdn/) ·
[Bunny limits](https://bunny.net/docs/cdn/limits.md) ·
[Bunny network limits](https://bunny.net/docs/cdn/performance/network-limits.md) ·
[Bunny purge](https://bunny.net/docs/cdn/purge-cache.md) ·
[Bunny token authentication](https://docs.bunny.net/cdn/security/token-authentication/advanced) ·
[Bunny caching](https://bunny.net/docs/cdn/smart-cache.md) ·
[Bunny cache key](https://bunny.net/docs/cdn/vary-cache.md) ·
[Cloudflare terms](https://www.cloudflare.com/service-specific-terms-application-services/) ·
[CloudFront pricing](https://aws.amazon.com/cloudfront/pricing/pay-as-you-go/)
