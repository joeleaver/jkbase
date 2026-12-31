# Managed databases (RhypeDB)

Every project can have its own **managed database**, a [RhypeDB](https://rhypedb.com) instance inside the
project's VM (or a VM of its own), backed up nightly, reachable from your laptop over TLS, and, when you want it,
enforcing **default-deny, per-user security rules**.

```toml
[project]
name = "my-app"

[database]
schema = "schema.rhype"    # your RhypeDB SDL schema
```

```bash
jkbase deploy                      # the database starts with the app
jkbase db backup                   # take a backup now
jkbase db key create --label ci    # a key to reach it from outside (shown once)
```

Your app talks to it on `127.0.0.1:4200` (HTTP) or `:4201` (native), with no credentials unless you turn on
[rules](#end-users-auth-and-rules).

## Turn one on

```toml
[database]
schema = "schema.rhype"    # required: path to the schema in your source
# size   = "4GiB"          # data-disk size (default 1 GiB)
# tier   = "colocated"     # "colocated" (default) or "dedicated"
# rules  = "rules.rhype"   # end-user auth and default-deny rules (below)
# engine = "rhypedb"       # the only value
```

- **`colocated`** (default) runs the database as a second process in your app's VM. It shares that VM's disk
  with your [volumes](disks.md).
- **`dedicated`** runs it in a **sibling VM** (1 vCPU, 1 GiB of memory) with a disk of its own, so a busy app and a
  busy database don't compete. Use it before you let untrusted clients reach it. Your app sees no difference.

`size` takes `GiB`/`MiB` and `GB`/`G` units. It counts in full against your storage quota, grows at a deploy that
raises it and never shrinks. With `colocated`, `[volumes] size` adds to it. [Disks](disks.md) has the details.

## Talk to it from your app

- HTTP query plane: `http://127.0.0.1:4200`
- Native wire (what RhypeDB's client uses, subscriptions included): `127.0.0.1:4201`

Point the `@rhypedb/client` package at `127.0.0.1:4201`, or `POST http://127.0.0.1:4200/query` directly. The
database is never routable from the internet by itself.

## Search

Mark a `String` field `@fulltext` and query it with `.matches`: BM25-ranked keyword search with required terms
(`+draft`), phrases (`"due date"`), prefix terms (`camera*`) and an optional English stemmer
(`@fulltext(analyzer: "english")`). The index follows every write; adding `@fulltext` to a filled type backfills in
the background.

```
type Post {
    title: String @fulltext(analyzer: "english")
}
```
```
Post.matches(.title, "+invoice \"due date\"", k: 20)   # objects in rank order, each with a "score"
```

Vector search (`Vector<N>` with `@index`, queried by `.similar`) works with vectors your app supplies. The managed
engine has no embedding model, so `@vectorize` isn't available.

## Reach it from your laptop or CI

The database's wire is plaintext, so outside access goes through a TLS edge at `<project>.db.<domain>` (for
example `my-app.db.jkbase.app:443`) by way of a local proxy:

```bash
jkbase db key create --label ci       # prints a JKBD… id and a jkbd_… secret, shown once
export JKBASE_DB_ACCESS_KEY_ID=JKBD0123456789ABCDEF
export JKBASE_DB_SECRET=jkbd_xxxxxxxxxxxx
jkbase db proxy --project my-app      # listens on 127.0.0.1:4200
```

Point your RhypeDB client at `127.0.0.1:4200`; the proxy forwards to the database's native wire. The connection is
TLS 1.3, pinned to your project's host name, and the key is checked before any byte reaches the database.
A database asleep wakes for it.

`jkbase db key list` and `jkbase db key rm <id>` manage keys (25 per project). Use the variables rather than the
`--access-key-id` and `--secret` flags, so the secret stays out of your shell history. `--listen` changes the local
address. For a private edge, `--ca-file` adds a trusted certificate; it never skips verification.

## Backups and restore

Backups run **nightly** and on demand:

```bash
jkbase db backup                 # take one now, and wait for it
jkbase db backups                # id, time, size, status, and how the last restore ended
jkbase db restore <backup_id>    # OVERWRITES the database; asks for the project name (--force skips), then waits
```

- The newest 14 good ones are kept. A nightly one that fails is tried again after half an hour, then after
  pauses that grow to a day. One backup at a time per project.
- The server keeps a checksum of each and checks the file weekly and before a restore. A `damaged` one can't be
  restored and changes nothing; an `unchecked` one is from before checksums and can be.
- These live on the server's disk. Where the operator has turned on off-server copies they are also sent
  elsewhere: [Backups](backups.md). A dedicated database isn't on your app's disk, so
  [disk backups](disks.md) don't cover it.
- A restore from the server's own copies you do yourself. If the server itself is lost, the operator brings a copy
  back, and then you run `jkbase db restore`.

## Delete a dedicated database

```bash
jkbase db drop            # asks for the project id (--force skips)
```

This deletes the dedicated database and its disk for good, and frees the storage they reserve, for example after you
leave the `dedicated` tier. A co-located database is not touched. Back up first. If `jkbase.toml` still says
`tier = "dedicated"`, the next deploy starts an empty one.

## End users: auth and rules

By default the database is for **your own backend**: your server talks to it on loopback and does its own
authorization. To let end users' clients reach the data, combine two things.

**1. A token issuer per project.** jkbase signs EdDSA (Ed25519) JWTs for your users but keeps **no end-user
accounts**. Your backend signs users in however it likes, then asks for a token with an issuer key:

```bash
jkbase auth key create --label backend   # prints a jkbk_… issuer key, shown once (25 per project)
```

```
POST https://auth.jkbase.app/v1/projects/<project-id>/token                  # Bearer jkbk_…
     {"sub": "user-123", "ttl": 3600, "claims": {}}
GET  https://auth.jkbase.app/v1/projects/<project-id>/.well-known/jwks.json  # public keys, no auth
```

Tokens last an hour unless you set `ttl` (60 seconds to 24 hours). `jkbase project list` prints each project's id.
`jkbase auth mint --sub <user> --key jkbk_…` (or `JKBASE_ISSUER_KEY`; `--claim k=v`, `--ttl`) makes one for local
development. `jkbase auth signing-keys` and `jkbase auth jwks` show the signing keys. `jkbase auth rotate` changes
the signing key and keeps the old one valid for about a day; `--hard` drops it at once.

**2. Rules:** default-deny, relationship-aware authorization, checked by the database.

```toml
[database]
schema = "schema.rhype"
rules  = "rules.rhype"
tier   = "dedicated"       # recommended before untrusted clients
```

With `rules` set, the project's public keys are given to the database at deploy and it checks each user's token
itself. Without `rules` there is no end-user enforcement.

**With `rules` on, every query is checked, from your own backend and through `jkbase db proxy` too.** A request without a user's token is
anonymous and gets only what your rules allow anyone. Over HTTP, send the token along:

```bash
curl -H "Authorization: Bearer $USER_TOKEN" -d '...' http://127.0.0.1:4200/query
```

> The database gets the public keys at deploy, so **redeploy after `jkbase auth rotate`**.

## In the console

The [console](console.md)'s database pages browse tables, run queries, view and edit the schema, and manage keys and
backups. **Save & redeploy** in the schema editor redeploys with the new schema and rolls back if the database
doesn't come up with it. Change your schema file too, or your next `jkbase deploy` puts the old one back.

## Limits

| | |
|---|---|
| Data disk | 1 GiB by default, within your storage quota |
| Backups kept on the server | 14 |
| Largest backup | 16 GiB |
| Access keys / issuer keys per project | 25 / 25 |
| What a database key reaches | that project's database only; keep it like a password |

## What isn't there

- No clustering or replicas; a single instance per project.
- No end-user accounts, sign-in pages or password handling: bring your own.
- No server-side embeddings, and no engine other than RhypeDB.
- No browser-direct access to the database from the internet. Outside clients use the database key through
  `jkbase db proxy`, which belongs on a machine you trust.
