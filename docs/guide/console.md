# Web console

The browser console manages your projects without the CLI. On the hosted platform it is at
`https://console.jkbase.app`; on your own it is at `https://console.<your domain>` once the operator has
deployed it (it is itself a jkbase site).

```text
1. Open the console and choose "Create Account": your email and a password (8 characters or more).
2. Copy the API token it shows you, for the CLI:  jkbase login --token <YOUR_TOKEN>
3. Continue to the console, pick "+ New Project", then deploy from your terminal.
```

After that, sign in with your email and password. The token is kept in your browser until you **Sign Out**.
The profile icon opens your account: your email, **Replace This Token**, **Create Another Token** and
**Change Password**. An account made with `jkbase init` has no password, so it uses the token and the CLI.

## The tabs

| Tab | What you do there |
|---|---|
| **Overview** | Counts, deploy status and the VM's status |
| **Hosting** | The project's address and an example of multi-site hosting |
| **Domains** | Add a domain, see the DNS records, **Verify** or **Re-verify**, check HTTPS, **Remove** |
| **Functions** | The project's functions |
| **Servers** | Servers and their logs: **Follow logs**, **Errors only**, how many lines |
| **Deployments** | History, **Roll back**, **Restart server** |
| **Storage** | Buckets and files (upload, download, delete), access keys, the CDN and slow-tier status, **Disk backups** |
| **Database** | For a [managed database](databases.md): **Tables**, **Query**, **Schema** (edit, **Save & redeploy**), **Connect** (database keys), **Backups** (create, restore) |
| **Mail** | Ask for approval, domains, [mailboxes](mailboxes.md), [sending](sending-mail.md) keys, recent failures, addresses not sent to, mail that is waiting |
| **Usage** | CPU used, and bandwidth and storage against their caps |
| **Secrets** | Add and delete [secrets](secrets.md) |
| **Settings** | Project id and name, **Delete Project** |

Your S3 secret and database credentials never reach the browser: the console reads storage and the database
through your login.

## What isn't there

Use the [CLI](cli.md) for:

- deploying code (from your terminal or [git](deploying.md));
- connecting a repository and push tokens;
- [UDP ports](udp-services.md) and the database's auth keys;
- changing [quotas](quotas.md) (the Usage tab points to `jkbase quota`);
- build-minutes and the account's project limit, which aren't shown;
- setting your own mail server name;
- anything for the operator.
