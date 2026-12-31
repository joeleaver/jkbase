# How it works

jkbase runs every project in its own Firecracker microVM on a server you (or the hosted platform) operate.
This page says what happens to a request, and to a project, so you know what to expect.

```bash
jkbase deploy        # built on the server, then booted in the project's own VM
curl https://my-app.jkbase.app/
```

## The pieces

- **One server process** (`jkbase-server`) is the control plane, the HTTPS proxy and the VM orchestrator. Mail
  has its own edge process (`jkbase-mail`).
- **Routing and TLS.** The proxy terminates HTTPS (certificates from Let's Encrypt: a wildcard by DNS-01,
  custom domains by HTTP-01, your wildcard domains by DNS-01 through a CNAME), maps the `Host` to a project
  and forwards the request to its VM. Some names are the platform's own: `api.` (control API), `storage.`
  (object storage), `auth.` (database sign-in tokens), `<project>.db.` (database access) and
  `<project>.files.` (public files). The console is an ordinary jkbase project at `console.<domain>`. Raw UDP
  is routed by port, not by name.
- **A VM per project.** Each boots its own kernel under Firecracker, with a layered read-only
  root file system (a shared base and a per-language runtime) plus your app's layer. An agent inside it mounts
  the layers, gives your app its secrets, runs servers, functions and the database, and serves HTTP.

## Sleeping and waking

An idle project goes to sleep after 5 minutes by default, saved as a snapshot; the next HTTP request or UDP
datagram wakes it. A project over its monthly bandwidth limit is put to sleep and stays there until the month
turns or the limit is raised ([quotas](quotas.md)).

## Requests when a VM stops

A deploy, restart, rollback, sleep or delete stops a VM.

- A `GET` or `HEAD` that has no answer yet goes to the next VM, once. Any other request the VM was handed gets
  a `502`, as your app may have acted on it already.
- Requests that arrive while a deploy, restart or rollback swaps the VM wait up to 30 seconds for the new one.
- A `GET` that takes your app longer than the idle timeout runs again after the sleep, and gets a `502` if the
  app falls asleep over it a second time.
- A response that has begun is cut off so that the client sees it is incomplete, and WebSockets close. Going to
  sleep leaves those two open: they go on when the snapshot wakes.

## Static files

Where the operator has switched it on (the hosted platform has, for everyone), the proxy answers static
requests itself from the live deployment, so a sleeping site needs no wake. A page of a project that also has
an app wakes it in the background. Text, scripts, `.wasm`, `.json`, `.svg` and the like, up to 128 MiB each,
go out as Brotli or gzip to browsers that accept it, with nothing to configure: the copies are made after a
deploy. These bytes count towards bandwidth. Anything else goes to the VM. See [static sites](static-sites.md)
and [public files](public-files.md), which can also go out through a CDN.

## Storage

The single-host defaults are an embedded database for the platform's records, loop devices for data disks and
the local file system for blobs. These sit behind a pluggable interface; backends for etcd, Ceph and S3 exist
behind build flags but are not the production path. The platform never depends on S3 for its own state.

## Why microVMs instead of containers?

Because every tenant is assumed hostile. A shared kernel is a shared fate; a hypervisor boundary is not. Every
project boots its own kernel; builds run in sealed VMs that can reach only allowed package registries, with the
network removed before compiling; shared layers are integrity-checked with dm-verity; and a data disk can be
attached to one VM at a time.

## Status

One server is the only production setup today; there is no multi-node cluster or failover.

| Working | Notes |
|---|---|
| Static sites, [servers](servers.md) (Bun, Node, Rust, Python, Go, Dockerfile), [functions](functions.md) (Rust, JavaScript) | |
| [UDP services](udp-services.md) | no raw TCP |
| [Managed database](databases.md) (RhypeDB) | backups, end-user rules; single instance |
| [Object storage](object-storage.md), [secrets](secrets.md), [domains](domains.md), [quotas](quotas.md) | |
| [Public files](public-files.md), CDN | off on a self-hosted server until set up; the CDN needs a budget from the operator |
| Mail [from](sending-mail.md) and [to](receiving-mail.md) your app, [mailboxes](mailboxes.md) | need the operator's approval; no webmail |
| [Backups](backups.md) off the server, [disk backups](disks.md) | set up by the operator; disk backups are opt-in |
| Push-to-deploy, the [console](console.md) | |

On a platform you run yourself, the optional ones are off until you set them up
([self-hosting](../self-hosting.md#optional-features)).
