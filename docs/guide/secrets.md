# Managing secrets

```bash
jkbase secret set STRIPE_KEY=sk_live_...
jkbase secret list
jkbase secret rm STRIPE_KEY
```

Secrets are scoped to the project from your `jkbase.toml` (or pass `--project`). They're injected
into your server's environment and **never** touch the on-disk deployment artifact — they live only
in the per-VM metadata image. Reserved vars (`PORT`/`HOME`/`HOSTNAME`/`PATH`) can't be clobbered by a
secret, no matter how creatively you name it.

A change applies on your next `jkbase deploy` — or, without a rebuild, with **`jkbase restart`**,
which re-injects current secrets/env and restarts the server in place:

```bash
jkbase secret set STRIPE_KEY=sk_live_...
jkbase restart                 # apply it now, no rebuild (deploy rebuilds from source)
```
