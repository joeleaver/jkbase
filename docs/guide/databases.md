# Managed databases (RhypeDB)

Every project can have its own **managed database** — a [RhypeDB](https://rhypedb.com) instance that
boots inside the project's microVM (or a dedicated sibling VM), backed up automatically, reachable
from your laptop over TLS, and — when you want it — enforcing **default-deny, per-user security
rules** against verified end-user identities. No database to provision, patch, or babysit.

## Turn one on

Add a `[database]` table pointing at a RhypeDB schema file in your source tree:

```toml
[database]
schema = "schema.rhype"    # REQUIRED: your RhypeDB SDL schema
# size   = "4GiB"          # data-disk size (default 1 GiB — bump it for a real workload)
# tier   = "colocated"     # "colocated" (default) or "dedicated"
# rules  = "rules.rhype"   # opt into end-user auth + default-deny rules (see below)
# engine = "rhypedb"       # only value
```

- **`colocated`** (default) runs the database as a second supervised process inside your app's VM —
  zero extra moving parts.
- **`dedicated`** runs it in a **sibling VM** for noisy-neighbor isolation (and the required posture
  before you expose it to untrusted clients). From your app's point of view the two are
  byte-identical.

`size` accepts binary (`GiB`/`MiB`) and decimal (`GB`/`G`) units, case-insensitive. A `colocated` database shares its
disk with your servers' volumes; `[volumes] size` adds room for those ([Servers](servers.md)).

## Talk to it from your app

Inside the VM the database is on loopback, open to your own app (which the platform trusts) — no
credentials needed:

- HTTP query plane: `http://127.0.0.1:4200`
- Native wire (what RhypeDB's client uses, including subscriptions): `127.0.0.1:4201`

Point RhypeDB's client — the `@rhypedb/client` package — at `127.0.0.1:4201` (or hit
`POST http://127.0.0.1:4200/query` directly). The database is **loopback-only and never routable**
from the internet.

## Search

Mark a `String` field `@fulltext` and query it with `.matches` — BM25-ranked keyword search with
required terms (`+draft`), phrases (`"due date"`), prefix terms (`camera*`), and an optional English
stemmer (`@fulltext(analyzer: "english")`). The index is kept in step with every write; adding
`@fulltext` to a populated type backfills in the background (`.matches` on that field reports
progress until it's built).

```
type Post {
    title: String @fulltext(analyzer: "english")
}
```
```
Post.matches(.title, "+invoice \"due date\"", k: 20)   # objects in rank order, each with a "score"
```

Vector search (`Vector<N>` fields with `@index`, queried by `.similar`) works with vectors your app
supplies. The managed engine ships without an embedding model, so `@vectorize` (server-side
text-to-vector) isn't available.

## Reach it from your laptop or CI

RhypeDB's native wire is plaintext, so external access rides a TLS edge at `<project>.db.<domain>`
(e.g. `my-app.db.jkbase.app:443`) fronted by a local sidecar. Mint a reach-plane key, then run the
proxy:

```bash
jkbase db key create --label ci        # prints a JKBD… id + a jkbd_… secret (shown ONCE — save it)

export JKBASE_DB_ACCESS_KEY_ID=JKBD0123456789ABCDEF
export JKBASE_DB_SECRET=jkbd_xxxxxxxxxxxx
jkbase db proxy --project my-app       # listens on 127.0.0.1:4200, tunnels to my-app.db.jkbase.app:443
# → point RhypeDB's client at 127.0.0.1:4200 (the sidecar forwards to the DB's native wire — 4201 exists only inside the VM)
```

The tunnel is TLS 1.3, SNI-pinned, verified against public roots; the key authenticates before any
bytes reach the database. `jkbase db key list` / `jkbase db key rm <id>` manage keys. (Prefer the
env vars over `--access-key-id`/`--secret` flags so the secret stays out of your shell history. For
a private/on-prem edge, `--ca-file` *adds* a trust anchor — it's never a skip-verify mode.)

## Backups & restore

Backups run **automatically nightly** and can be taken on demand. The newest 14 are retained (hard
ceiling 45 per project). One that fails is tried again after half an hour, then after pauses that grow to a day:

```bash
jkbase db backup                 # take one now (blocks until complete)
jkbase db backups                # list: id, created, size, status; and how the last restore ended
jkbase db restore <backup_id>    # DESTRUCTIVE overwrite — prompts for the project name (--force to skip),
                                 # then waits and says how it ended
```

The server keeps a checksum of each backup and holds the file against it: weekly, and before every restore, which changes
nothing if the file isn't what was stored. Such a backup is listed as `damaged` and can't be restored; it takes no good one's
place, and is checked once more before it is deleted. One from before checksums were kept is listed as `unchecked`, and can
be restored.

## End-user auth & rules (the Firestore-style path)

By default the managed database is **"for your own trusted backend"** — your server talks to it over
loopback and does its own authorization. To let *end users'* clients touch the data directly, jkbase
gives you two pieces that snap together:

**1. jkbase-Auth — a per-project JWT issuer.** jkbase mints EdDSA (Ed25519) JWTs for your users but
**stores no end-user accounts** — *your* backend authenticates users however it likes, then mints a
per-user token with an issuer key:

```bash
jkbase auth key create --label backend   # prints a jkbk_… issuer key (shown ONCE)
```

Your backend presents that `jkbk_…` key to the issuer to mint a short-lived per-user token:

```http
POST https://auth.jkbase.app/v1/projects/<project-id>/token   # Bearer jkbk_… → a per-user EdDSA JWT
GET  https://auth.jkbase.app/v1/projects/<project-id>/.well-known/jwks.json   # public JWKS (anonymous)
```

Your `<project-id>` (distinct from the project name) is printed by `jkbase project create` and
`jkbase project list`.

`jkbase auth mint --sub <user> --key jkbk_…` does the same from the CLI for local development.
`jkbase auth rotate [--hard]`, `jkbase auth signing-keys`, and `jkbase auth jwks` manage the signing
key (soft rotation keeps the old key in the JWKS for ~24h; `--hard` revokes it immediately).

**2. Rules — default-deny, relationship-aware authorization.** Add `rules` to `[database]`:

```toml
[database]
schema = "schema.rhype"
rules  = "rules.rhype"     # verified end-user principal + default-deny rules
tier   = "dedicated"       # recommended before untrusted clients
```

With `rules` set, jkbase bakes the project's public JWKS into the database VM at deploy, and RhypeDB
verifies each end user's JWT **offline** and enforces your rules against the verified principal —
Firestore-style. Without `rules`, there's no end-user enforcement (the trusted-backend model above).

> **v1 caveat:** the JWKS is baked at deploy, so after a `jkbase auth rotate` you must **redeploy**
> for the database VM to pick up the new key.

You can also browse tables, run queries, edit the schema, and manage keys/backups from the
[web console](console.md)'s **Database studio** — no sidecar required.
