# Deploying

Three ways to get code live, all first-class:

**1. From your machine.** The primary path:

```bash
jkbase deploy
```

**2. Push-to-deploy over git.** `connect` only mints a token and adds a local `jkbase` remote (it
touches `.git/config`, nothing tracked); a push to `main` builds and deploys. One that arrives during
another build, a restart or a rollback is built and deployed right after it:

```bash
jkbase repo connect          # mint a push token + add the local `jkbase` remote
git push jkbase main         # build + deploy
```

**3. GitHub Actions.** Opt into a workflow explicitly (it writes a *tracked* file, so it's never a
surprise side effect):

```bash
jkbase repo github           # scaffold .github/workflows/jkbase-deploy.yml — then commit it
#   set the token from `repo connect` as the JKBASE_GIT_TOKEN repo secret, and
#   every push to main/master deploys via Actions.

jkbase repo token            # re-mint the token (revokes the old one)
jkbase repo disconnect       # revoke the token + remove the remote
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
