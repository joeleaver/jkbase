# CLI reference

`jkbase` is the command line for everything on a jkbase platform. Run `jkbase <command> --help` for the
full options of any command.

```bash
jkbase login --token <YOUR_TOKEN>    # once per machine; sign up in the console to get one
jkbase project create my-app
cd my-app                            # a directory with a jkbase.toml
jkbase deploy
jkbase logs -f
```

Install it, and keep it current with `jkbase upgrade`. This page describes the code as it is now; where a
command or option needs a CLI newer than 0.3.0, it says so.

## Options and login

- **`--project <name>`** picks the project. Inside a project directory it is read from `jkbase.toml`.
- **`--api <url>`** picks the platform (default `https://api.jkbase.app`). Put it after the command, and
  give it each time for a self-hosted platform: there is no environment variable for it.
- **The token** is `$JKBASE_TOKEN` if set, else the one `jkbase login` saved in `~/.jkbase/credentials`.
  `jkbase login` without `--token` asks for it.
- **`--json`** exists on `deploy`, `restart`, `logs`, `backup` and `backup-status`.

## Account

| Command | What it does |
|---|---|
| `jkbase init <email>` | On a platform that has no account yet: create the first one. Elsewhere it is refused |
| `jkbase login [--token <t>]` | Save your API token |
| `jkbase token replace` | Make a new token and revoke this one |
| `jkbase token new` | Make another token; this one keeps working |
| `jkbase account` | Your account id and how many projects you have of how many |
| `jkbase quota` | A project's limits; `--set-…` changes them ([quotas](quotas.md)) |

## Projects

| Command | What it does |
|---|---|
| `jkbase project create <name>` | Create a project |
| `jkbase project list` | List your projects |
| `jkbase project info [name]` | Show one project |
| `jkbase project delete <name>` | Delete it. `--force` skips the question. `--delete-mailboxes` also deletes its mailboxes and all their mail, for good |
| `jkbase usage` | This month's CPU, bandwidth, storage and build-minutes |
| `jkbase secret set KEY=value` | Set a [secret](secrets.md) |
| `jkbase secret list` / `secret rm <KEY>` | List or remove secrets |
| `jkbase logs` | Recent log lines. `-f` follows, `--service <name>`, `-n <lines>` (200) |

## Deploy

See [Deploying](deploying.md).

| Command | What it does |
|---|---|
| `jkbase deploy` | Upload, build and go live. `--rebuild` rebuilds targets whose inputs didn't change; `--no-cache` also drops the dependency caches |
| `jkbase deployments` | Deployment history |
| `jkbase rollback` | Back to the previous version, or `--version <n>`. `--force` skips the question |
| `jkbase restart` | Restart with the current secrets and environment, without a rebuild. `--force` |

## Repo (push to deploy)

| Command | What it does |
|---|---|
| `jkbase repo connect` | Connect a git push URL and add a `jkbase` remote (`--no-remote` only prints the token) |
| `jkbase repo github` | Write a GitHub Actions workflow that pushes to jkbase (`--print` shows it) |
| `jkbase repo token` | Replace the push token; the old one stops working |
| `jkbase repo disconnect` | Remove the connection |

## Domains

See [Routing & custom domains](domains.md).

| Command | What it does |
|---|---|
| `jkbase domain add <domain>` | Add a domain or subdomain (`--site <name>` binds it to one site) |
| `jkbase domain verify <domain>` | Check the DNS records and switch it on |
| `jkbase domain list` / `domain rm <domain>` | List or remove |

## Storage

See [Object storage](object-storage.md).

| Command | What it does |
|---|---|
| `jkbase access-key issue` | Make an S3 access key (`--label`); the secret is shown once |
| `jkbase access-key list` / `access-key rm <id>` | List or revoke keys |
| `jkbase slow-tier` | The slow storage tier: what is kept there, its price and budget |

## CDN

| Command | What it does |
|---|---|
| `jkbase cdn` | Whether the project's public files are on the CDN, and its budget |

The operator sets the budget: see [Operator commands](#operator-commands) and [public files](public-files.md).

## Backups

See [Backups](backups.md) and [Disks](disks.md).

| Command | What it does |
|---|---|
| `jkbase backup` | The copies kept off the server. `--files` lists files not sent yet (`--limit` 100, at most 500; `--after`) |
| `jkbase backup disk on` / `off` | Nightly copies of the app's data disk, billed (`--yes` doesn't ask). Not shown in `--help` |
| `jkbase db backup` / `db backups` / `db restore <id>` | A managed database's own backups (below) |

## Databases

See [Managed databases](databases.md).

| Command | What it does |
|---|---|
| `jkbase db key create` / `list` / `rm <id>` | Database access keys (`--label`) |
| `jkbase db proxy` | A local port that reaches the database. `--listen` (127.0.0.1:4200); key from `JKBASE_DB_ACCESS_KEY_ID` and `JKBASE_DB_SECRET`; `--db-host`, `--port` (443), `--ca-file` |
| `jkbase db backup` | Back up now |
| `jkbase db backups` | List backups |
| `jkbase db restore <id>` | Restore one, replacing the data (`--force` doesn't ask) |
| `jkbase db drop` | Delete a dedicated database's disk (`--force`) |
| `jkbase db rewrite-covers` | Maintenance for search indexes, see [databases](databases.md) |

## Auth (your app's end users)

For verified sign-in against a [database's](databases.md) rules.

| Command | What it does |
|---|---|
| `jkbase auth key create` / `list` / `rm <id>` | Issuer keys for your backend |
| `jkbase auth mint --sub <user> --key <secret>` | Mint a token (`--claim k=v`, `--ttl`, `--issuer`). Prefer `JKBASE_ISSUER_KEY` to `--key` |
| `jkbase auth rotate` | New signing key; the old one stays valid about 24 hours. `--hard` drops it at once |
| `jkbase auth signing-keys` | List signing keys |
| `jkbase auth jwks` | Print the public keys (`--issuer`, default `https://auth.jkbase.app`) |

## Mail

Mail needs the operator's approval. See [sending](sending-mail.md) and [receiving](receiving-mail.md).

| Command | What it does |
|---|---|
| `jkbase mail approval request` / `status` | Ask to use mail (`--note`), or see where it stands |
| `jkbase mail domain add` / `list` / `verify <d>` / `rotate <d>` / `remove <d>` | Your mail domains; `rotate` makes a new signing key |
| `jkbase mail key create` / `list` / `revoke <id>` | Keys your app sends with (`--label`) |
| `jkbase mail outbound request` / `status` | Ask to send (`--note`), or see where it stands |
| `jkbase mail suppression list` / `remove <address>` | Addresses that are no longer sent to |
| `jkbase mail log` | Recent sends (`--failed`, `--limit` 50) |

## Mailboxes

See [Mailboxes](mailboxes.md).

| Command | What it does |
|---|---|
| `jkbase mail mailboxes enable` / `disable` / `status` | Switch a project's mailboxes on or off |
| `jkbase mail mailboxes delete` | Delete the mail disk and every mailbox, for good (`--confirm <project>`) |
| `jkbase mail mailboxes restored` | After the operator restored your mail |
| `jkbase mail mailboxes server-name set` / `list` / `check` / `rm <name>` | A server name of your own for mail programs (`rm --release` gives it up for good). Needs a CLI newer than 0.3.0 |
| `jkbase mail mailbox add <address>` | New mailbox (`--quota 512M`, `5G`) |
| `jkbase mail mailbox list` / `set <address>` | List; change `--quota`, `--add-alias`, `--remove-alias` |
| `jkbase mail mailbox suspend` / `resume <address>` | Stop and start a mailbox |
| `jkbase mail mailbox rm <address>` | Delete; its mail is destroyed after 30 days, until then `undelete` |
| `jkbase mail mailbox password add <address> --name <what>` | Make an app password; `password list`, `password rm <address> <tag>` |
| `jkbase mail mailbox invite <address>` | A one-time setup link (`--cancel`) |
| `jkbase mail mailbox export <address>` | Export into a bucket (`--bucket`; without it, progress) |
| `jkbase mail mailbox held list` / `deliver` / `rm` | Mail that is waiting (`--all <address>`; `rm -y`) |
| `jkbase mail mailbox settings` / `log` | Settings for mail programs; recent activity (`--limit` 50) |

## L4 (raw UDP)

See [UDP services](udp-services.md).

| Command | What it does |
|---|---|
| `jkbase l4 ls` | The project's public UDP ports |

## Upgrade

| Command | What it does |
|---|---|
| `jkbase upgrade` | Install the latest CLI release. `--check` only looks; `--version 0.2.0`; `--force` reinstalls |

## Operator commands

For whoever runs the platform. They take `--admin-token` or `$JKBASE_ADMIN_TOKEN`; on a server without an
admin token they do nothing.

| Command | What it does |
|---|---|
| `jkbase account --id <id> --set-max-projects <n>` | How many projects an account may have |
| `jkbase quota --set-…` with the token | Raise limits past the default ([quotas](quotas.md)) |
| `jkbase l4 pin <name> <port>` | Give a service a chosen public port |
| `jkbase backup-status` | How off-server backups stand across the platform (`--json`) |
| `jkbase cdn budget --set 500GB` | A project's CDN budget (`2TB`; `0` stops the CDN) |
| `jkbase cdn on` / `off` / `resume` / `zones` | Put a project on the CDN or take it off; resume; manage the zone pool ([CDN operations](../cdn-operations.md)) |
| `jkbase mail approval queue` / `approve <p>` / `revoke <p>` | Who may use mail |
| `jkbase mail outbound queue` / `approve <p>` | Who may send |
| `jkbase mail outbound pause` / `unpause <p>` / `global-pause on\|off` | Stop sending (`--stream`, `--note`) |
| `jkbase mail suppression lift <p> <address>` | Lift a suppression |
| `jkbase mail admin …` | Mail VMs, mailbox limits (`limits <p> --mailboxes <n>`), upgrades, restores, the platform's mail domain |

`--as-operator` (with the admin token) sets up mail for a project that isn't yours, on `mail domain`
`add`, `list`, `verify`; `mail outbound` `request`, `status`; `mail mailboxes` `enable`, `status`; and `mail
mailbox` `list`, `add`, `set`. Except on `mail mailboxes enable`, it needs a CLI newer
than 0.3.0. See [Operating mail](../operating-mail.md).
