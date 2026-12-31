# CLI reference

| Command | What it does |
|---|---|
| `jkbase init <email>` | Initialize a platform + create the first admin account |
| `jkbase login --token <tok>` | Authenticate with an existing token (or pipe on stdin) |
| `jkbase token replace` | Replace the token you are signed in with; only that one stops working |
| `jkbase token new` | Make one more token, for another device or CI |
| `jkbase project create <name>` | Create a project |
| `jkbase project list` | List your projects |
| `jkbase project info <name>` | Show a project's details |
| `jkbase project delete <name> [--delete-mailboxes]` | Delete a project (and purge its data + secrets). One that has mailboxes asks for its name first, or takes the flag |
| `jkbase deploy [--json]` | Build + deploy the current project |
| `jkbase restart [--force] [--json]` | Restart the server, re-injecting secrets, **without** a rebuild |
| `jkbase rollback [--version N] [--force]` | Roll back to a previous deployment |
| `jkbase deployments` | Show deployment history |
| `jkbase logs [-f] [--service X] [-n N] [--json]` | Tail server logs (`-f` to follow) |
| `jkbase usage` | Month-to-date metered usage (CPU, bandwidth, storage downloads, storage, build-minutes), and your account's projects against its limit |
| `jkbase account` | The account you are signed in to: email, id, and projects against its limit |
| `jkbase slow-tier` | Slow storage tier: stored (and not yet moved), budget, reads, estimated cost |
| `jkbase backup [--files [--after V] [--limit N]] [--json]` | Backups off the server: last copies and whether they have every file as it is now, files not sent yet and why, and share of the account's limit used |
| `jkbase quota [--set-storage-gib N] [--set-bandwidth-gib N] [--set-build-minutes N]` | Show / restrict per-project quotas |
| `jkbase secret set\|list\|rm` | Manage secrets |
| `jkbase access-key issue\|list\|rm` | Manage S3 object-store access keys |
| `jkbase db key create\|list\|rm` | Manage managed-database reach-plane access keys |
| `jkbase db proxy` | Local sidecar tunneling RhypeDB's client to the managed DB over TLS |
| `jkbase db backup\|backups\|restore <id>` | Take / list / restore managed-database backups |
| `jkbase auth key create\|list\|rm` | Manage jkbase-Auth issuer keys (`jkbk_…`) |
| `jkbase auth rotate\|signing-keys\|jwks\|mint` | Rotate the signing key; inspect keys/JWKS; mint a token (dev) |
| `jkbase domain add\|verify\|list\|rm` | Manage custom and [wildcard](domains.md#wildcard-domains) domains (`add --site <name>` to bind to one site) |
| `jkbase l4 ls` | List a project's allocated raw-UDP ports (discover the public port) |
| `jkbase repo connect\|github\|token\|disconnect` | Push-to-deploy: mint token/remote, scaffold CI, rotate, revoke |

Every command that hits the control API takes `--api URL` (default `https://api.jkbase.app`), placed
after the subcommand; the token can also come from `$JKBASE_TOKEN`. (`jkbase auth jwks`/`mint` use
`--issuer` instead, default `https://auth.jkbase.app`.) Platform operators have two more:
`jkbase l4 pin <name> <port>` and raising quotas above defaults via `--admin-token`
(`$JKBASE_ADMIN_TOKEN`) — both no-ops on a server started without an admin token. Every project gets
**1000 build-minutes** a month by default (wall clock per build VM, one VM per target); a project
owner's `jkbase quota --set-build-minutes N` can lower its own cap or raise it to the default; where an
operator granted more, the owner can't go past that grant, and lowering it below the default gives the
grant up. With the admin
token, `jkbase quota --set-build-mem-mib N` sizes a project's build VMs (1024–32768 MiB; `0` returns
it to the server default). `--set-build-timeout SECS` gives its build VMs longer to run
(1800–3600 s; default 1800, which is 30 minutes) and `--set-build-vcpus N` more CPUs (1–16;
default 4); `0` clears either. `--set-files-requests-per-sec N` (default 500) and
`--set-files-downloads N` (default 1024) are the operator's too: a project's limits at the public files
address (`docs/files-address.md`). The timeout only lengthens the offline compile: the network window
before the seal stays a fixed 600 s for every project. Tenants can't set any of these. A longer
timeout holds its memory longer: the build next in line may wait for a running one to end, about
30 minutes behind default builds and 60 behind a project granted more. Every build VM on the host
reserves its memory (guest RAM plus VMM headroom) from one shared budget (`jkbase-server --build-mem-budget-mib`, default 18432 — four
default VMs); vCPUs are not budgeted. Waiting builds are admitted fairly across tenants — the tenant
holding the least goes first, so one account's backlog never stalls another's — and a build that
can't get memory within 2 hours (twice the longest build-VM timeout) fails as "capacity busy", so a
bigger VM queues instead of overcommitting the box. Once a deploy's build is admitted,
`jkbase deploy` polls for the project's build timeout plus 5 minutes. (CLI 0.2.1 and older stop
waiting after 12 minutes and say the build did not finish; it carries on, and goes live if it
succeeds.)

**Accounts.** An account may have **20 projects** by default. Every project counts: running, asleep,
never deployed, or still being deleted. An account at or over its limit can't create another; the
projects it has keep deploying, restarting and waking. With the admin token,
`jkbase account --id ACCOUNT --set-max-projects N` raises or lowers it (the owner finds the id with
`jkbase account`). New accounts are limited too: 10 an hour and 20 a day from one address, 30 an hour
and 100 a day on the whole platform. Signing in to an existing account is not affected.
