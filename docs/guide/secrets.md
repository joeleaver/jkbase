# Secrets

A secret is a value the platform hands to your servers and functions as an environment variable, so it never
sits in your repo.

```bash
jkbase secret set STRIPE_KEY=sk_test_...
jkbase secret list                 # names only; values are never returned
jkbase restart                     # apply it now, without a rebuild
jkbase secret rm STRIPE_KEY
```

Secrets belong to the project named in your `jkbase.toml` (or pass `--project`).

## When a change applies

A change applies at your next `jkbase deploy`, or without a rebuild with **`jkbase restart`**, which puts the
current secrets in place and restarts your app. `restart` asks for confirmation (`--force` skips it). A rollback
also picks up the current secrets.

## Rules

- **Names** are letters, digits and `_`, not starting with a digit. Values can't contain NUL characters.
- **`PORT`, `HOME`, `HOSTNAME` and `PATH`** are reserved: a secret with one of these names is ignored.
- A secret overrides a build-provided variable of the same name, such as `NODE_ENV`.
- **Where they go:** servers get them in their environment; functions read them as `process.env` (JavaScript)
  or `std::env` (Rust). Static sites get none: anything in your site's files is public.
- They're kept out of your build and out of the deployed code.

## What isn't there

- No reading a value back, and no per-server or per-environment secrets: every server and function of the
  project gets all of them.
