# Self-hosting jkbase

So you want to run the whole circus yourself. Respect. jkbase boots real microVMs, so the host needs
**KVM** — a bare-metal Linux box, or a VM/VPS with **nested virtualization** enabled. Today the host
tooling is **Debian/Ubuntu only** (it's all `apt` + a Wolfi/apko image bake; the *images* are
portable, the bake scripts are not).

## Local (development box)

For hacking on jkbase itself, or kicking the tires. `tools/dev` is one idempotent, pin-aware command
that takes a fresh checkout to a working build+runtime box — no more stitching seven scripts together
by hand and wondering which one you forgot.

**You need:** Debian/Ubuntu, a writable `/dev/kvm`, passwordless `sudo`, and `rustup`. (`tools/dev
preflight` checks all of it and tells you what's missing — no guessing.)

```bash
git clone https://github.com/joeleaver/jkbase && cd jkbase

./tools/dev deps        # apt packages + rust targets + adds you to the `kvm` group
#   ↑ log out and back in once so the kvm group membership takes effect

./tools/dev all         # the heavy lifting, all cached + idempotent:
                        #   Firecracker, the 6.12 guest kernel, the language build
                        #   toolchains (bun/node/rust/python/go/dockerfile + the function
                        #   and trunk toolchains), and the shared base layers. Re-run it
                        #   anytime; it only rebuilds what actually changed.

./tools/dev net         # per boot: the build bridge + firewall + cgroup (root)
./tools/dev doctor      # all green? you're good.
./tools/dev test        # optional: the on-box gauntlet — builds a real app in a
                        #   microVM and curls it for an HTTP 200. Proof, not vibes.
```

`tools/dev <stage>` runs any single stage; `--check` is a dry-run that tells you what each stage
*would* do without touching anything. Stages: `preflight deps assets rust kernel toolchains
baselayers rootfs net all doctor test`.

To actually **run the platform** locally and deploy to it:

```bash
sudo bash tools/setup-bridge.sh    # the runtime network bridge (jkbr0), once per boot

sudo ./target/release/jkbase-server \
  --data-dir   /var/jkbase \
  --fc-dir     .firecracker \
  --agent-bin  target/x86_64-unknown-linux-musl/release/jkbase-agent \
  --build-net \
  --build-proxy-any-port 3129
# --build-net: builds fetch dependencies through the fenced egress proxy.
# --build-proxy-any-port: enables `builder = "dockerfile"` builds (`tools/dev net` opened 3129).

jkbase init you@example.com --api http://127.0.0.1:9090   # bootstrap your local platform
```

Locally there's no wildcard DNS or TLS, so the proxy listens on `:8080` (default `--proxy-port`) and
you reach a deployed site by sending its `Host:` header to `http://127.0.0.1:8080`. The S3 object
store rides along automatically: the server binds it on `127.0.0.1` (`--storage-port`, default 9091)
and the proxy routes `storage.<domain>` to it — no extra process to run.

## Remote (production server)

One command from your workstation provisions a fresh server end to end — system deps, Firecracker, a
release build of jkbase, the **6.12 guest kernel** (built on the box; the layered runtime needs
erofs/overlay), the systemd unit (with socket activation for zero-bounce restarts), and the isolated
build network:

```bash
./tools/provision.sh you@your-server.example.com    # SSH target needs passwordless sudo
```

It clones the repository on the server over SSH, so the server needs access to it; the URL is in the script's
"Build jkbase" phase.

**Set your domain first.** The unit it writes, `/etc/systemd/system/jkbase.service`, has `--domain jkbase.app`.
Change it to yours, then `sudo systemctl daemon-reload`. Running `provision.sh` again writes the unit anew.

Then, on the server side (`provision.sh` prints these as it finishes):

1. **DNS creds (wildcard TLS via DNS-01)** — fill in `/var/jkbase/.env`. The wildcard cert is issued
   over ACME DNS-01, so jkbase needs to write a TXT record to your zone. Pick a provider with
   `ACME_DNS_PROVIDER` (default `cloudflare`):
   ```ini
   ACME_EMAIL=you@example.com

   # ACME_DNS_PROVIDER=cloudflare   (default)
   CLOUDFLARE_API_TOKEN_FILE=/var/jkbase/secrets/cloudflare-api-token
   CLOUDFLARE_ZONE_ID=...

   # …or any RFC2136 (dynamic-update) DNS server — BIND/Knot/PowerDNS/etc:
   # ACME_DNS_PROVIDER=rfc2136
   # RFC2136_NAMESERVER=ns1.your-domain.com:53
   # RFC2136_TSIG_NAME=acme-key
   # RFC2136_TSIG_SECRET_FILE=/var/jkbase/secrets/rfc2136-tsig   # holds base64, as in a BIND key file
   # RFC2136_TSIG_ALGORITHM=hmac-sha256    # or hmac-sha384 / hmac-sha512
   # RFC2136_ZONE=your-domain.com          # defaults to --domain
   ```
   Each secret is a file, alone on one line, owned by root and mode 0600; the server refuses to start
   on any other. Paste it in, so it reaches neither the shell's history nor `ps`:
   ```bash
   sudo sh -c 'umask 077 && cat > /var/jkbase/secrets/cloudflare-api-token'   # paste, Enter, Ctrl-D
   ```
   `JKBASE_ADMIN_TOKEN_FILE` gives the platform-operator admin token the same way. The values themselves
   (`CLOUDFLARE_API_TOKEN=` and so on) still work, but never in the unit's `Environment=`: systemd shows
   those to every local user ([docs/server-secret-files.md](server-secret-files.md)).

   With RFC2136, the host must be able to reach the nameserver (UDP/53, the update target), and the
   zone you update must be the one Let's Encrypt resolves publicly. The same backend issues tenant
   [wildcard domains](guide/domains.md#wildcard-domains)' certificates by writing TXT records under
   `ACME_DELEGATION_ZONE` (default `_acme-delegation.<domain>`, inside the zone above — no extra
   credentials; the server refuses to start if it isn't inside `RFC2136_ZONE`). Changing it later
   breaks every tenant's existing `_acme-challenge` CNAME, so pick it once.
   `ACME_DIRECTORY_URL` (+ `ACME_CA_ROOT` for its HTTPS root, if not public) points issuance at
   another ACME CA — a private one (step-ca, …) or Pebble for tests; it overrides `--acme-staging`.
   Tenant certificate orders share your ACME account, so they're capped: `TENANT_ACME_ORDERS_PER_3H`
   (default 60, across all tenants — the rest of Let's Encrypt's 300/3 h stays reserved for the
   platform's own certs), of which `TENANT_ACME_RENEWAL_RESERVE_PERCENT` (default 33) only renewals
   may use and any one tenant may take at most `TENANT_ACME_MAX_SHARE_PERCENT` (default 25); plus
   `TENANT_ACME_ORDERS_PER_DAY` (default 20 per tenant, persisted).
2. **Build toolchains** — provisioning bakes no language toolchains. To serve the languages
   above you additionally need the per-language toolchain images (`bun.ext4`, `node.ext4`,
   `rust.ext4`, `python.ext4`, `go.ext4`, `dockerfile.ext4`, plus `jkbuild-function.ext4` for
   functions and `trunk.ext4` for trunk sites) and the shared base layers (base + node + rust +
   rhypedb runtimes). Bake them with `tools/dev toolchains` / `tools/dev baselayers` and drop the
   results in `/var/jkbase/toolchains` and `/var/jkbase/baselayers`. *(Automating this in
   `provision.sh` is on the list.)*
3. **Start it:** `ssh you@your-server 'sudo systemctl start jkbase'`
4. **Point DNS:** `*.your-domain.com → your server's IP`. The wildcard covers each project's
   subdomain plus the reserved hosts `api.`, `storage.`, `console.`, `auth.`, and per-project
   `<project>.db.`.
5. **Open UDP** (only if you use [raw UDP services](guide/udp-services.md)) — allow inbound **UDP
   20000–30000** (plus any admin-pinned port) at your cloud/edge firewall. jkbase opens its own host
   firewall, but can't open your provider's.
6. **Bootstrap:** `jkbase init you@example.com --api https://api.your-domain.com`. The CLI talks to
   `api.jkbase.app` unless told otherwise, so give `--api` on every command.

Ship a code update later with:

```bash
./tools/deploy-server.sh you@your-server.example.com    # pull, rebuild, drain, restart (host + agent)
```

`deploy-server.sh` ships the host binary and agent rootfs but **not** the build toolchain images.
When you change the build pipeline (the `jkbuild` lifecycle) or a toolchain input, rebake the
toolchains in place. This one runs **on the server**, as the deploy user:

```bash
cd ~/jkbase
./tools/rebake-toolchains.sh [LANG …]    # default: the toolchains already in /var/jkbase/toolchains
```

It bakes the build CA into the images, from `/var/jkbase/build-ca/ca.crt` (made by
`tools/gen-build-ca.sh`, or pass `--ca`). Without it, every language image except `dockerfile` is skipped.

## The firewall rule for VM processes

A VM's process makes no connections of its own: what its guest sends comes by the VM's network device. The server says
so to the firewall too. The chain `JKJAILOUT`, first in `OUTPUT` of the table `mangle`, for IPv4 and IPv6, drops what
processes with the uid of a jailed VM send: 90000, 200002–200254 and 210002–210254. **Give no user or service of the
host one of these uids**, subordinate ids (`/etc/subuid`) of containers included. Ubuntu's range for the first user,
100000–165535, has none of them; the one for the second, 165536–231071, does, so give that user another.

The server puts the rules up when it starts, reads them back every 30 seconds and before it starts a VM in a jail, and
puts back what is missing, also after a `ufw reload`. Other rules are left alone. If another program holds the
firewall's lock it tries for up to 5 seconds. A server that can't put them up logs an error and runs, but starts no VM in
a jail until it can. On a kernel without IPv6 (`ipv6.disable=1`) the IPv4 rules are enough.
`sudo iptables -t mangle -vnL JKJAILOUT` shows them; the counts should be 0.

They stay when the server stops, and do no harm to an earlier release. To remove them, stop the server first, or it puts
them back:

```bash
for t in iptables ip6tables; do
  sudo $t -w -t mangle -D OUTPUT -j JKJAILOUT
  sudo $t -w -t mangle -F JKJAILOUT
  sudo $t -w -t mangle -X JKJAILOUT
done
```

## Memory for builds

All build VMs reserve their memory from one budget, `jkbase-server --build-mem-budget-mib` (default 18432, enough
for four default build VMs). Builds that don't fit wait their turn. Set it to the memory the host can spare beside
its project VMs; the server refuses to start if it is too small for one default build VM.

## Optional features

Each is off until you set it up. The operator doc says how, and how to switch it off again.

| Feature | Read |
|---|---|
| Mail for apps | [mail-activation-runbook.md](mail-activation-runbook.md), then [operating-mail.md](operating-mail.md) |
| Mailboxes | [mail-vm.md](mail-vm.md), [mailbox-client-ports.md](mailbox-client-ports.md) |
| Public files address, `<project>.files.<domain>` (needs its own `*.files.` DNS record) | [files-address.md](files-address.md) |
| CDN for public files | [cdn-operations.md](cdn-operations.md) |
| Static files served without the VM, compressed | [static-edge-rollout.md](static-edge-rollout.md) |
| Off-server backups and restores | [keeper.md](keeper.md), [restore-control.md](restore-control.md), [restore-files.md](restore-files.md) |
| Server secrets as files (for a server set up before provisioning did it) | [server-secret-files.md](server-secret-files.md) |
| The check before each start | [start-check.md](start-check.md) |

The web console (`sites/console`) is a jkbase site you deploy yourself. It points at
`https://api.jkbase.app`; change `API` in `sites/console/js/state.js` to your API host first.
