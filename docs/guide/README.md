# Guides

How to use jkbase, one topic per page. New here? Start with the [quickstart](../../README.md#quickstart).
The guides use the hosted platform's addresses (`jkbase.app`); on a platform of your own, put your
domain in their place and see [self-hosting](../self-hosting.md) for what the operator switches on first.

## Build and run

| Guide | What it covers |
|---|---|
| [Static sites](static-sites.md) | One site or several, single-page apps, response headers, compression, caching, Trunk builds |
| [Servers](servers.md) | Apps built from source or a Dockerfile, monorepos, build limits, rebuilds |
| [Functions](functions.md) | Small request and cron handlers in Rust or JS/TS (experimental) |
| [Raw UDP services](udp-services.md) | Game servers, voice servers, custom protocols |
| [Deploying](deploying.md) | CLI, git push, GitHub Actions, ignoring files, rollback |
| [Routing and domains](domains.md) | Routes, custom domains, wildcard domains, certificates |
| [Secrets](secrets.md) | Keys and passwords your app reads from its environment |

## Store

| Guide | What it covers |
|---|---|
| [Managed databases](databases.md) | RhypeDB: setup, search, access from outside, backups, per-user rules |
| [Object storage](object-storage.md) | S3-compatible buckets, access keys, SDKs, slow storage tier |
| [Public files and the CDN](public-files.md) | Downloads for everyone from a bucket, and a CDN in front of them |
| [Data disks](disks.md) | Files your app writes: size, growth, disk backups |
| [Backups](backups.md) | What is copied off the server, what isn't, and how it comes back |

## Mail

| Guide | What it covers |
|---|---|
| [Sending mail](sending-mail.md) | Your domain, DNS records, approval, keys, streams, limits, bounces |
| [Receiving mail](receiving-mail.md) | Mail that arrives in your app as a request |
| [Mailboxes](mailboxes.md) | Mailboxes for people: mail programs, aliases, calendars, moving a domain over |

## Reference

| Page | What it covers |
|---|---|
| [`jkbase.toml`](jkbase-toml.md) | Every setting, with defaults |
| [CLI](cli.md) | Every command |
| [Quotas and limits](quotas.md) | What counts, how much you get, what happens at the limit |
| [Web console](console.md) | What each tab does |
| [How it works](how-it-works.md) | Sleep and wake, requests during a deploy, why microVMs |
