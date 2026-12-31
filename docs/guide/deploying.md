# Deploying

A deploy uploads your source, builds it on the server and switches your project to the new version.

```bash
cd my-app                 # a directory with a jkbase.toml
jkbase deploy             # upload, build, go live
jkbase deployments        # the history
jkbase rollback           # back to the previous version
```

The command waits for the build and prints a line for each server and function; "reused" means its inputs
were unchanged since an earlier build. `--rebuild` builds everything from scratch, `--no-cache` also drops
the dependency caches, and `--json` prints the result as JSON. See [jkbase.toml](jkbase-toml.md) for what a
project declares.

## Three ways to deploy

**1. From your machine:** `jkbase deploy`.

**2. Push over git.** `connect` makes a push token and adds a `jkbase` remote to your repository (it touches
only `.git/config`):

```bash
jkbase repo connect          # the token is shown once
git push jkbase main         # build and deploy
```

Only the branch `main` deploys. A push that arrives while a build, restart or rollback is running is deployed
right after it.

**3. GitHub Actions.** This writes a workflow file, which you commit:

```bash
jkbase repo github           # .github/workflows/jkbase-deploy.yml; --print only shows it
```

Set the token from `repo connect` as the repository secret `JKBASE_GIT_TOKEN`. Every push to `main` or
`master` then deploys.

```bash
jkbase repo token            # replace the token; the old one stops working
jkbase repo disconnect       # remove it
```

## Leaving files out of a deploy

`node_modules`, `.git` and `target` are never uploaded. List anything else under `[project]`:

```toml
[project]
name   = "my-app"
ignore = [".env*", "data", "**/*.log", "public/drafts"]
```

Globs are relative to the project root, in the same dialect as `exclude` (`*` stays inside one path
segment, `**` crosses them, so `*.log` is top-level only and `**/*.log` is everywhere). A matching
directory drops its whole subtree. Ignored paths never leave your machine on `jkbase deploy`, and the
platform drops them again when it receives the source, so a git push gets the same result. They're
never served by a site, never mounted in a build, and never part of a build key. `jkbase.toml` itself
is always kept. Your `.gitignore` isn't consulted: a deploy may need a locally built `dist/` that git
ignores.

`ignore` is for the whole deployment. A target's `exclude` only trims what that one build sees.

## Versions and rollback

Each deploy is a new version. The newest 10 are kept, and the live one is never removed.

```bash
jkbase rollback                  # to the previous version; asks first (--force doesn't)
jkbase rollback --version 7      # to a given one
```

A rollback switches the live version without building. It doesn't undo your data: disks and databases stay as
they are.

## Restart

A restart applies the current [secrets](secrets.md) and environment without building:

```bash
jkbase secret set API_KEY=…
jkbase restart                   # --force doesn't ask
```

The project must have been deployed once.

## When a deploy is refused

A refused deploy leaves the previous version running. It can be refused because:

| Message is about | Do this |
|---|---|
| A deploy, build or rollback already in progress | Wait, then run it again |
| Storage or a data disk over the quota | Free space, ask for a smaller disk, or see [quotas](quotas.md) |
| Build-minutes used up | Wait for the month to turn, or ask the operator |
| Over the bandwidth limit | [Quotas](quotas.md): no deploys, pushes, restarts or rollbacks until it lifts |
| The host is full | Try again in a minute |
| A database tier change | See [databases](databases.md) |

A build that fails changes nothing either.

## Long builds

A build may wait for memory before it starts, and then runs for at most 30 minutes (more where the operator
granted it, see [quotas](quotas.md)). `jkbase deploy` waits for the build limit plus 5 minutes after the last
sign of progress; CLI 0.2.1 and older give up after 12 minutes. Giving up doesn't stop the build: it carries
on and goes live. Check `jkbase deployments` before running it again.

## What isn't there

- No preview or staging deployments: use a second project.
- No branches other than `main` on the git push.
- No uploading of a prebuilt binary: servers and functions are built on the platform from your source.
