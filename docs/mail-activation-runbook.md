# Managed mail: production activation runbook (M6)

Turns on managed mail on the single prod host (`ubuntu@54.39.17.150`, OVH, `eno1` =
`54.39.17.150`). Design and threat model: `docs/managed-mail-design.md` (§4 "As built" lists, §9
M6). Each step has a **check** (how you know it worked) and an **undo**. Run the steps in order.
Stop at the first check that fails.

Written 2026-12-16 from read-only checks of prod and AWS (the "Starting state" section). Nothing in
this document has been run on prod yet. Re-read the starting state on the day: if any of it has
changed, stop and fix this document first.

## Joe's choices, before anything starts

| # | Choice | Options | Recommendation |
|---|---|---|---|
| J1 | **Where the mail DNS records live** | **A:** under `m.jkbase.app`, in the `jkbase.app` zone. **B:** under `m.jkhost.app`, in the separate `jkhost.app` zone. | **B.** A Cloudflare token can't be narrowed below a zone, so in A the mail token can edit every `jkbase.app` record (`api.`, `storage.`, the wildcard). In B a leaked token reaches only `jkhost.app`. **Decide before the first tenant verifies a domain:** tenant CNAMEs point into the suffix, so changing it later means every tenant re-publishes their records. |
| J2 | When to run it | Two `jkbase` restarts (steps 2 and 4). Each kills in-flight builds. | A quiet hour. Check builds before each restart (step 0.3). |
| J3 | Test project and domain | Needs a server app and a custom domain on **a subdomain**, e.g. a new project `mail-smoke` on `mailtest.joeleaver.com`. | A subdomain. `joeleaver.com`, `willleaver.com` and `penneyknightly.com` all receive their mail at Google (apex MX → `aspmx.l.google.com`), so **never point an apex MX at jkbase.** |
| J4 | First real senders | Joe's projects, then lost-conn (D11). | After step 8 passes. |

**SES production access was DENIED.** On 2026-12-16 `sesv2 GetAccount` returned
`ProductionAccessEnabled: false` and `Details.ReviewDetails.Status: DENIED` (case
`179743782000608`), not pending. The account is still in the sandbox: 200 messages a day, 1 a
second, and only to verified addresses or the SES mailbox simulator. Steps 0–9 all work in the
sandbox. Real tenants' mail to real inboxes (J4) waits until Joe answers the case in AWS Support
Center and AWS grants access.

The variant-specific values used below:

| Value | Variant A | Variant B (recommended) |
|---|---|---|
| `SUFFIX` | `m.jkbase.app` | `m.jkhost.app` |
| Cloudflare zone of the token | `jkbase.app` (same zone id as `CLOUDFLARE_ZONE_ID` in `jkbase.service`) | `jkhost.app` (zone id from the Cloudflare dashboard, zone overview page) |
| `ZONE_ID` | the `jkbase.app` id | the `jkhost.app` id |

The suffix must have at least three labels (`MailDnsGuard::new`), so bare `jkhost.app` is refused.
The MX host is **`mx.jkbase.app` in both variants**: the cert manager issues `mx.{--domain}` only
(`jkbase-proxy/src/tls/mx.rs`), so the `mx` A record always goes in `jkbase.app`.

## Who does what

Needs **Joe's hands** (only he can do it):

- Answer the SES case (above).
- Create the Cloudflare token and put it on the box (step 3.1).
- Add the explicit `mx.jkbase.app` A record in Cloudflare (step 5).
- Open TCP :25 in the OVH edge firewall (step 6.1).
- The test domain's DNS (J3): the custom-domain record and the three mail CNAMEs (step 7).
- Click the SNS e-mail confirmation (step 10).

Needs **Joe's yes**; an agent then runs it:

- Each `jkbase` restart (steps 2 and 4).
- Opening :25 in ufw (step 6.2).
- Approving the test project for sending (step 7.4).
- Raising the events queue's retention to 14 days (step 3.5). This changes an existing AWS resource.
- Creating the SNS topic, subscription and both alarms (step 10). These are new AWS resources.
- Verifying a personal address as an SES identity, if he wants a real-inbox test before
  production access (step 7.7). This is also a new AWS resource.

Everything else is an agent's to run.

## Starting state (read-only checks, 2026-12-16)

Prod:

- **Code:** prod runs `89195c5` (PR #155). Main is at `5a686f5`. Step 2 ships every merge since,
  not just mail: #154 M1, #156 M2, #157/#158/#163 docs, #159 proxy TLS split, #160 M2b, #161 M4,
  #162, #164 M3, #165 AUP, and whatever lands before the day.
- **Projects:** 31 under `/var/jkbase/hosting`. None is named `m`, `mail` or `mx`, and the proxy
  answers `project not found` for all three hosts.
- **Mail:** nothing installed. There is no `jkbase-mail` user, no `/usr/local/bin/jkbase-mail`,
  no `/etc/jkbase-mail`, no `/var/lib/jkbase-mail`, no mail units and no `JKBASE_MAIL_*` setting.
- **No `/var/jkbase/.env`** and no `/var/jkbase/secrets`. `jkbase.service` has no
  `EnvironmentFile`. Its settings are in drop-ins under `/etc/systemd/system/jkbase.service.d/`
  (`10-drain`, `20-build-cgroup`, `20-sockets`, `30-build-net` with the full `ExecStart`, and
  `40-admin-token` at 0600). The unit comment in `jkbase-mail.service` says the server's mail
  settings go in `/var/jkbase/.env`; this runbook uses a new 0600 `EnvironmentFile` instead
  (step 4.1).
- **Ports:** nothing listens on :25, :465 or :587.
- **Firewall:** ufw is active with default deny in; it allows 22, and 80/443 on `eno1` only.
  `JKRUNFW` has no :587 rule yet; it arrives with step 2 (`setup-bridge.sh` is re-synced and runs
  as `ExecStartPre`).
- **systemd 255.** The submission socket's access-list behaviour (§4(d) "As built in M3") was
  checked on systemd 259. Step 9 re-proves it on 255.
- **DNS:** the host resolves through systemd-resolved (`127.0.0.53`, upstream OVH `213.186.33.99`),
  not through jkbase-server's forwarder (that one is `172.16.0.1:53`, for VMs only). The design's
  M4 note ("the host's is jkbase-server's forwarder on 172.16.0.1") doesn't match prod. Loopback
  isn't in the edge's `IPAddressDeny`, so the edge's default (the system resolver) works. Step 3.3
  checks it. From the box, `1.1.1.1:53` timed out over UDP and TCP; `9.9.9.9` answered.
- **Public DNS:** `mx.jkbase.app` and `m.jkbase.app` resolve to `54.39.17.150`, but only through the
  `*.jkbase.app` wildcard. `jkhost.app` is on Cloudflare (same nameservers) and has a wildcard to
  the host too. `jkbase.app` itself has no MX, SPF or DMARC record. **The zone does hold another service's
  mail records**, `resend._domainkey.m`, `send.m` and `rsend.m`: never touch them. Our DNS writer can't (`MailDnsGuard`).
- **Builds:** none running (`/sys/fs/cgroup/jkbase-build` empty, `/var/jkbase/bj` empty).

AWS (account 315720995216, `ca-central-1`), all as §4(f) "As built in M2" lists them:

- SNS topic `jkbase-mail-events`. `SignatureVersion` 2. The policy allows only `ses.amazonaws.com`
  to publish, with `aws:SourceAccount` = ours. One confirmed `sqs` subscription to the events
  queue. It is the only SNS topic in the region.
- SQS `jkbase-mail-events`. SSE-SQS, **4-day retention** (PR #166 needs 14: step 3.5), 60 s
  visibility, 20 s wait. The policy allows
  only `sqs:SendMessage` from SNS with `aws:SourceArn` = the topic. Redrive goes to the DLQ at
  `maxReceiveCount` 5. Depth 0.
- SQS `jkbase-mail-events-dlq`. 14-day retention. The policy denies other accounts. Redrive is
  allowed only from the events queue. Depth 0.
- IAM `jkbase-mail-send`: one inline policy (SES send with `ses:TenantName` like `prj-*`; SQS
  receive/delete/visibility on the events queue only). One active key, created 2026-12-15. It
  matches `~/.jkbase/mail/ses-send.env` on Joe's machine.
- IAM `jkbase-mail-control`: one inline policy (tenants, configuration sets and identities, all
  `prj-*` / `identity/*`; can't send). One active key, which matches
  `~/.jkbase/mail/ses-control.env`. Before mailboxes are switched on it must also allow
  `ses:GetEmailIdentity` on `identity/*`; without it every letter waits.
- SES: no tenants, identities or configuration sets (the sandbox proofs were cleaned up).
  Production access was DENIED (above).
- CloudWatch: no alarms in the region.

## 0. Pre-checks (right before step 2, and 0.1–0.3 again before step 4)

All commands on prod: `ssh ubuntu@54.39.17.150`.

0.1 **No project named `m`, `mail` or `mx`** (the reservation stops new ones only; an existing one
would stop resolving once records exist under `m.`):
```bash
sudo ls /var/jkbase/hosting | grep -Ex 'm|mail|mx' || echo OK-none
```
Check: prints `OK-none`. Undo: nothing to undo. If one exists, stop and ask Joe.

0.2 **Nothing else on the mail ports:**
```bash
sudo ss -ltnp | grep -E ':(25|465|587)\s' || echo OK-free
```

0.3 **No build in flight.** Any `jkbase` restart kills build VMs, even a config-only one:
```bash
find /sys/fs/cgroup/jkbase-build -name cgroup.procs -exec cat {} + 2>/dev/null | wc -l   # 0
sudo find /var/jkbase/bj -mindepth 2 -maxdepth 2 | wc -l                                  # 0
```
Check: both `0`. If not, wait for the build to finish. Also tell the re-ofscp people before each
restart (they build often).

0.4 **Disk:** `df -h /` has room for a release build (it had 3.2 T free).

0.5 **No VM address claimed twice** (before step 2 only). Since PR #170, a source address that
more than one VM allocation claims names nobody (`project_for_ip_in`). After the restart, that VM's
DNS and mail lookups stop. Find and resolve any duplicate before deploying.

The authoritative answer is in the store's VM allocations (`Store::list_vm_allocations`), but the
running server holds `/var/jkbase/jkbase.redb` exclusively, and no read-only tool reads it yet. Until
one exists, check what is on disk. A slot's identity is fixed by its octet (`tapN` =
`172.16.0.(N+2)`, `tap.rs`), so every running VM's `handoff.json` and every hibernated VM's
snapshot names its address:
```bash
sudo python3 - <<'EOF'
import json, glob, re, collections, subprocess
seen = collections.defaultdict(set)
for f in glob.glob("/var/jkbase/run/*/handoff.json"):
    for ip in set(re.findall(r"172\.16\.0\.\d+", json.dumps(json.load(open(f))))):
        seen[ip].add(f.split("/")[4])
for f in glob.glob("/var/jkbase/snapshots/*/*/snapshot"):
    out = subprocess.run(["grep", "-aoE", "tap[0-9]+", f], capture_output=True, text=True).stdout.split()
    for t in set(out):
        seen["172.16.0.%d" % (int(t[3:]) + 2)].add(f.split("/")[4])
print(len(seen), "addresses;", {ip: sorted(p) for ip, p in seen.items() if len(p) > 1} or "none shared")
EOF
```
Check: `none shared`. On 2026-12-16 it printed `26 addresses; none shared` (14 running VMs and 12
snapshots). This check can't see a stale row that has no VM behind it
(the case #170 names). If anything is shared, or once a store reader exists and shows a duplicate,
stop and get the fix procedure from #170's author before the restart.

## 1. Build and install the `jkbase-mail` binary

**Run this after step 2**, which pulls the new code. It comes first only because step 3 needs the
binary. `deploy-server.sh` doesn't build or install `jkbase-mail`, so do it by hand, on the commit
step 2 deployed. This first time, no edge is running yet, so the order between server and edge
doesn't matter. On every later upgrade it does (see "After activation").
```bash
cd ~/jkbase && source ~/.cargo/env && source tools/join-ops-cgroup.sh
cargo build --release -p jkbase-mail 2>&1 | tail -3
sudo install -m 0755 -o root -g root target/release/jkbase-mail /usr/local/bin/jkbase-mail
/usr/local/bin/jkbase-mail --help | grep -E -- '--(sqs-queue-url|smtp-hostname|submission-hostname|dns-server)'
```
Check: all four flags are listed. If a flag was renamed since this runbook, fix the runbook first.
Undo: `sudo rm /usr/local/bin/jkbase-mail`.

If `/usr/local/sbin/jkbase-start-check` is there, ask it before each restart of the edge on a new
build: `sudo jkbase-start-check judge edge` ([start-check.md](start-check.md)). Refused: don't restart. Run
`sudo jkbase-start-check restore edge`, which puts the last build that started back, and install a newer one.

## 2. Deploy the host (restart 1 of 2: Joe's yes)

Run step 0 first. Then, from Joe's machine at the repo root, on `main`:
```bash
./tools/deploy-server.sh ubuntu@54.39.17.150
```
No mail setting exists yet, so this restart changes no behaviour: the mail reconciler has no
provider and publishes nothing, there is no edge socket, and `mail.jkbase.app` isn't routed.

Check:
- The script ends with `API ready`, and the sites deploy.
- `git -C ~/jkbase log --oneline -1` on prod shows the expected main.
- `sudo iptables -S JKRUNFW | grep 587` shows the `ACCEPT` rule, and
  `sudo iptables -S INPUT | grep 587` shows the weak-host `DROP`.
- `sudo journalctl -u jkbase --since -10min | grep -i 'mail DNS reconciler'` shows
  `no provider configured`.
- A handful of sites answer 200, and `jkbase status` is normal.

Undo: roll the host back to `89195c5` the way any deploy is rolled back (check out the commit in
`~/jkbase`, rebuild, restart). Mail has no state yet, so there's nothing mail-specific to undo.

Then run step 1.

## 3. Edge prerequisites (no restart, nothing listening yet)

3.1 **Cloudflare token (Joe's hands).** In the Cloudflare dashboard, go to My Profile → API Tokens →
Create Token → Custom token:
- Permissions: **Zone · DNS · Edit** and **Zone · Zone · Read** (the reconciler reads the zone's name
  to check the suffix is inside it).
- Zone resources: **Include · Specific zone ·** `jkhost.app` (variant B) or `jkbase.app` (variant A).
- Client IP filtering: **Is in** `54.39.17.150` **and** `2607:5300:203:2896::1`. Prod reaches
  `api.cloudflare.com` over IPv6, so an IPv4-only filter fails the reconciler's zone check, and it
  then retries forever and publishes nothing. With both, the token works only from prod.
- No expiry, or one with a reminder card on Overboard.

Store it on the box (root-only, mode 0600, inside `/var/jkbase`, which the edge's sandbox can't
see). Record its existence (not its value) in Pimble Personal/Keys:
```bash
sudo install -d -m 0700 -o root -g root /var/jkbase/secrets
sudo sh -c 'umask 077 && cat > /var/jkbase/secrets/mail-dns-token'   # paste the token, Enter, Ctrl-D
sudo stat -c '%a %U:%G' /var/jkbase/secrets/mail-dns-token            # 600 root:root
sudo sh -c 'printf "Authorization: Bearer %s\n" "$(cat /var/jkbase/secrets/mail-dns-token)" \
  | curl -s -H @- https://api.cloudflare.com/client/v4/user/tokens/verify' | grep -o '"status":"[a-z]*"'
sudo sh -c 'printf "Authorization: Bearer %s\n" "$(cat /var/jkbase/secrets/mail-dns-token)" \
  | curl -s -H @- https://api.cloudflare.com/client/v4/zones/ZONE_ID' | grep -o '"name":"[^"]*"' | head -1
```
Check: `"status":"active"`, and the zone name is `jkhost.app` (B) or `jkbase.app` (A). `printf` is a
shell builtin, so the token never shows up in `ps`. Never use the token in
`~/dev/dns-migration/.cf_token` for this. Undo: delete the file and roll the token in Cloudflare.

3.2 **User, directories, SES keys.** From Joe's machine (the key files are in `~/.jkbase/mail/`):
```bash
ssh ubuntu@54.39.17.150 'sudo useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin jkbase-mail && id -u jkbase-mail'
ssh ubuntu@54.39.17.150 'sudo install -d -m 0700 -o root -g root /etc/jkbase-mail'
ssh ubuntu@54.39.17.150 'sudo sh -c "umask 077 && cat > /etc/jkbase-mail/ses-send"' < ~/.jkbase/mail/ses-send.env
ssh ubuntu@54.39.17.150 'sudo sh -c "umask 077 && cat > /var/jkbase/secrets/ses-control"' < ~/.jkbase/mail/ses-control.env
ssh ubuntu@54.39.17.150 'for f in /etc/jkbase-mail/ses-send /var/jkbase/secrets/ses-control; do sudo stat -c "%n %a %U" $f; sudo grep -c "^AWS_" $f; done'
```
Check: both files are `600 root` and have 2 `AWS_` lines. Note the uid that `id -u` printed. The
edge gets `ses-send` through `LoadCredential` (systemd copies it to a private path the edge can
read). Undo: `sudo userdel jkbase-mail` and remove both files.

3.3 **The edge's resolver.** The default (no `--dns-server`) is the system resolver, systemd-resolved
on loopback, which the edge's `IPAddressDeny` doesn't block. Prove it under the same network
sandbox, as the edge's user:
```bash
sudo systemd-run --wait --pipe -q -p User=jkbase-mail \
  -p IPAddressDeny="10.0.0.0/8 172.16.0.0/12 192.168.0.0/16 169.254.0.0/16 100.64.0.0/10 fc00::/7 fe80::/10" \
  dig +short gmail.com MX
```
Check: Google's MX lines come back. (This is a transient unit; it leaves nothing behind.) If you'd
rather not share resolved's cache with the host, use `--dns-server 213.186.33.99` (OVH's resolver,
resolved's own upstream) in step 4.2 instead. Don't use `1.1.1.1`: it times out from this box. The
real proof is step 8's `spf=pass dkim=pass` on a Gmail message.

3.4 **Units.** Install them, but don't enable them yet:
```bash
cd ~/jkbase
sudo install -m 0644 tools/units/jkbase-mail.service tools/units/jkbase-mail-smtp.socket \
  tools/units/jkbase-mail-submission.socket /etc/systemd/system/
```
Then add the activation drop-in. It is the unit's `ExecStart` with the submission flags (M3) added,
which the unit file has only as a comment:
```bash
sudo install -d -m 0755 /etc/systemd/system/jkbase-mail.service.d
sudo tee /etc/systemd/system/jkbase-mail.service.d/10-activation.conf >/dev/null <<'EOF'
[Service]
ExecStart=
ExecStart=/usr/local/bin/jkbase-mail \
    --listen 127.0.0.1:9097 \
    --policy-socket /run/jkbase/mail-edge/policy.sock \
    --spool-dir /var/lib/jkbase-mail/spool \
    --backend ses \
    --ses-credentials-file ${CREDENTIALS_DIRECTORY}/ses-send \
    --ses-region ca-central-1 \
    --sqs-queue-url https://sqs.ca-central-1.amazonaws.com/315720995216/jkbase-mail-events \
    --sns-topic-arn arn:aws:sns:ca-central-1:315720995216:jkbase-mail-events \
    --spool-max-mib 4096 \
    --smtp-hostname mx.jkbase.app \
    --smtp-max-connections 500 \
    --smtp-per-ip 10 \
    --smtp-memory-mib 384 \
    --submission-hostname mail.jkbase.app \
    --submission-max-connections 512 \
    --submission-per-vm 8
EOF
sudo systemctl daemon-reload
systemd-analyze verify /etc/systemd/system/jkbase-mail.service /etc/systemd/system/jkbase-mail-*.socket
```
Before writing it, diff it against the `ExecStart` in `tools/units/jkbase-mail.service` on the day.
If the unit's flags changed, carry the change over. Check: `systemd-analyze verify` prints no errors
for these units. Undo: remove the four files, then `daemon-reload`.

3.5 **Events queue retention: 4 → 14 days (Joe's yes).** Since PR #166 the edge's freshness window
and the server's replay memory assume 14 days (`sns::EVENTS_QUEUE_RETENTION_SECS`, §4(f)). The
retention is the longest server outage that loses no unreceived event. Use the AWS MCP `run_script`:
```python
await call_boto3(service_name="sqs", operation_name="SetQueueAttributes", region_name="ca-central-1",
    params={"QueueUrl": "https://sqs.ca-central-1.amazonaws.com/315720995216/jkbase-mail-events",
            "Attributes": {"MessageRetentionPeriod": "1209600"}})
```
Check: `GetQueueAttributes` shows `MessageRetentionPeriod` `1209600`. (The change can take up to
15 minutes to apply everywhere.) Undo: set it back to `345600`, but the edge built from #166 expects
14 days, so don't run it at 4.

## 4. Turn the server's mail side on (restart 2 of 2: Joe's yes)

4.1 **Server settings.** Use a root-only `EnvironmentFile`, so the values stay out of
`systemctl show`. Put in the uid from step 3.2 and the variant's `SUFFIX` and `ZONE_ID`:
```bash
sudo sh -c 'umask 077 && cat > /var/jkbase/mail.env' <<'EOF'
JKBASE_MAIL_SOCKET=/run/jkbase/mail-edge/policy.sock
JKBASE_MAIL_EDGE_UID=UID_HERE
JKBASE_MAIL_EDGE_ADDR=127.0.0.1:9097
JKBASE_MAIL_SES_REGION=ca-central-1
JKBASE_MAIL_SES_CONTROL_CREDENTIALS_FILE=/var/jkbase/secrets/ses-control
JKBASE_MAIL_SES_EVENTS_TOPIC_ARN=arn:aws:sns:ca-central-1:315720995216:jkbase-mail-events
JKBASE_MAIL_INBOUND_MX=mx.jkbase.app
JKBASE_MAIL_DNS_SUFFIX=<SUFFIX>
JKBASE_MAIL_DNS_ZONE_ID=<ZONE_ID>
JKBASE_MAIL_DNS_TOKEN_FILE=/var/jkbase/secrets/mail-dns-token
EOF
sudo sed -i "s/^JKBASE_MAIL_EDGE_UID=UID_HERE$/JKBASE_MAIL_EDGE_UID=$(id -u jkbase-mail)/" /var/jkbase/mail.env
sudo grep -nE 'UID_HERE|<' /var/jkbase/mail.env && echo 'FIX THE PLACEHOLDERS ABOVE'   # must print nothing
printf '[Service]\nEnvironmentFile=/var/jkbase/mail.env\n' | sudo tee /etc/systemd/system/jkbase.service.d/50-mail.conf >/dev/null
sudo systemctl daemon-reload
```
`JKBASE_MAIL_INBOUND_MX` is the server's `--mail-inbound-mx`. From this restart on, every marketing
message names `u-{token}@unsub.<SUFFIX>` and the reconciler publishes its MX (checked below), but
only the MX on `:25` records those unsubscribes. Set it here only because no marketing message goes
out before step 7, and `:25` answers from step 6.2. If step 6 is put off or undone, send no
marketing mail until `:25` answers again (or leave this line out and add it, with a restart, once it
does): with the flag on and the MX down, mailto unsubscribes wait in senders' queues.

4.2 **Restart.** Run step 0.3 again, then follow the `deploy-server.sh` pattern: write the upgrade
marker so VMs are re-adopted and orphaned build VMs reaped the usual way, then restart:
```bash
{ date +%s; echo $$; } | sudo tee /var/jkbase/.upgrading >/dev/null
sudo systemctl restart jkbase; sudo rm -f /var/jkbase/.upgrading
for i in $(seq 120); do
  curl -sf --max-time 3 http://127.0.0.1:9090/health >/dev/null && { echo API up; break; }
  systemctl is-active --quiet jkbase || { echo 'jkbase FAILED: read the journal, then undo step 4'; sudo journalctl -u jkbase -n 30 --no-pager; break; }
  sleep 5
done
```
A local misconfiguration stops boot: a bad suffix, one of zone id and token file without the other,
or an unreadable token file. The loop above stops when the unit fails. Then undo at once (below);
prod is down until you do.

Check:
- `sudo ls -l /run/jkbase/mail-edge/` shows `policy.sock` owned by the `jkbase-mail` uid, mode
  `srw-rw----`, and the directory is root 0711.
- `sudo journalctl -u jkbase --since -5min | grep -iE 'mail|mx cert'` shows no error. The reconciler
  checks the zone and starts publishing the platform records (the `unsub.` confirmation identity),
  and the cert manager logs `provisioning mx certificate via ACME DNS-01`.
- After a minute or two: `sudo ls -l /var/jkbase/certs/mx-*.pem` (the `mx.` cert exists), and
  `dig +short MX unsub.<SUFFIX> @9.9.9.9` returns `10 mx.jkbase.app.`
- Variant A only: `m.jkbase.app` gets more records under it. By the DNS standard the wildcard then stops
  answering for `m` itself; Cloudflare still answers. Either is fine, as no project is named `m`.

Undo: `sudo rm /etc/systemd/system/jkbase.service.d/50-mail.conf`, `daemon-reload`, then restart
`jkbase` (step 0.3 first). The records already published stay in the zone, harmless, until you
delete the `unsub.`/`dkim`/`bounce` records under `SUFFIX` by hand (in variant A, not the `resend`, `send` and
`rsend` ones beside them). The `mx.` cert stays in
`certs/`.

## 5. The `mx.jkbase.app` A record (Joe's hands)

`mx.jkbase.app` resolves today only through the wildcard. Pin it, so a wildcard change can never
take the MX away. In Cloudflare, zone `jkbase.app`, add: type **A**, name **`mx`**, value
**`54.39.17.150`**, **DNS only (grey cloud)**, TTL 300. A proxied record can't carry SMTP.

Check: `dig +short mx.jkbase.app A @9.9.9.9` returns `54.39.17.150`, and the Cloudflare dashboard
lists the record (not only the wildcard). Undo: delete the record. The wildcard still answers.

There is no MX record for `jkbase.app` itself; none is needed. Tenants publish `MX 10 mx.jkbase.app`
in their own zones (`jkbase mail domain list` prints it), and the reconciler publishes the one for
`unsub.<SUFFIX>`.

## 6. Start the edge, then open :25

6.1 **Start everything locally**, with :25 still closed at both firewalls:
```bash
sudo systemctl enable --now jkbase-mail-smtp.socket jkbase-mail-submission.socket
sudo systemctl enable --now jkbase-mail.service
```
Check:
- `systemctl is-active jkbase-mail jkbase-mail-smtp.socket jkbase-mail-submission.socket` shows
  three `active`.
- `sudo journalctl -u jkbase-mail -n 50 --no-pager` has no error. The SQS poller started, and the
  edge has the `mx-tls` cert. If the cert came after the edge started, the edge asks again every
  60 s until it has one.
- `sudo ss -ltnp | grep -E ':25 |172.16.0.1:587 |127.0.0.1:9097 '` shows all three listening (25
  and 587 held by systemd).
- `curl -s -o /dev/null -w '%{http_code}\n' -X POST https://mail.jkbase.app/v1/send` prints `401` (it needs a bearer key).
- `openssl s_client -starttls smtp -connect 127.0.0.1:25 -servername mx.jkbase.app </dev/null 2>/dev/null | openssl x509 -noout -subject -enddate`
  shows `CN = mx.jkbase.app`.
- `nc -w3 127.0.0.1 25 </dev/null` shows `220 mx.jkbase.app`.

Undo: step 11 (switch-off).

6.2 **Open :25 inbound.** In the OVH control panel (Joe's hands): Bare Metal Cloud → IP →
`54.39.17.150` → Edge Network Firewall. Add a rule: **Authorise, TCP, destination port 25**, above
any deny rule. On the box (Joe's yes):
```bash
sudo ufw allow in on eno1 to any port 25 proto tcp
```
Check, from a machine off the box (many home ISPs block outbound 25; a cloud shell works):
`nc -w5 54.39.17.150 25 </dev/null` shows `220 mx.jkbase.app`. Or use an online SMTP checker
against `mx.jkbase.app`. Undo: `sudo ufw delete allow in on eno1 to any port 25 proto tcp`, and
remove the OVH rule.
This check is the gate for marketing mail (step 4.1, `JKBASE_MAIL_INBOUND_MX`): no marketing send
before it passes.

## 7. First outbound (sandbox)

7.1 **Test project (J3).** A server app with an inbound route. Its custom domain must route to that
server (`[servers.web]`): inbound mail is POSTed to the app VM's :80, and the agent passes it on. See the appendix for a minimal Bun
app that also covers step 9. Add its custom domain on a subdomain (e.g. `mailtest.joeleaver.com`;
Joe's DNS) and wait until it's Active.

7.2 **Mail approval (Joe's yes).** Every kind of mail needs it first; without it `domain add`
answers 403. The admin token is read from the environment and never typed:
```bash
jkbase mail approval request --project mail-smoke --note "jkbase activation smoke test"
JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail approval approve mail-smoke
jkbase mail approval status --project mail-smoke     # approved
```
Undo: `JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail approval revoke mail-smoke`
(stops all its mail, deletes nothing; approving again restores it). The server is roll-forward
only from here: an older binary ignores mail approval, so a rollback lifts every revoke.

7.2a **Mail domain:**
```bash
jkbase mail domain add mailtest.joeleaver.com --project mail-smoke
jkbase mail domain list --project mail-smoke     # prints the three CNAMEs (+ the optional MX)
```
Joe adds the CNAMEs (`jk1._domainkey`, `jk2._domainkey`, `bounce`) in his zone, then:
`jkbase mail domain verify mailtest.joeleaver.com --project mail-smoke`. Check: the status is
verified.

7.3 **Request:** `jkbase mail outbound request --project mail-smoke --note "jkbase activation smoke test"`.

7.4 **Approve (Joe's yes).** This is the platform-operator command. The admin token is in
`~/.jkbase/admin-token` on Joe's machine; it is read from the environment and never typed:
```bash
JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail outbound approve mail-smoke
jkbase mail outbound status --project mail-smoke
```
Check: approved. Within a few passes, the provisioner creates the SES tenants and configuration sets
(`prj-<mail_id>-tx` / `-mk`) and the BYODKIM identity, and the reconciler publishes the domain's
records under `SUFFIX`: `dig +short TXT jk1.<dom-id>.dkim.<SUFFIX> @9.9.9.9`. Read-only on AWS
(AWS MCP `run_script`, never the AWS CLI): `sesv2 GetEmailIdentity` on the domain shows DKIM
`SUCCESS` and MAIL FROM `SUCCESS`. Undo: `JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail outbound pause mail-smoke`, then remove the
domain (`jkbase mail domain remove`). Teardown removes the SES resources.

7.5 **Key and simulator sends:**
```bash
jkbase mail key create --project mail-smoke --label smoke    # shown once
read -rs KEY                                                  # paste it; it stays out of history and argv
send() { printf 'Authorization: Bearer %s\nContent-Type: application/json\n' "$KEY" \
  | curl -s -w ' %{http_code}\n' -H @- https://mail.jkbase.app/v1/send \
    -d "{\"from\":\"smoke@mailtest.joeleaver.com\",\"to\":[\"$1\"],\"subject\":\"m6 smoke\",\"text\":\"hello\"}"; }
send success@simulator.amazonses.com
send bounce@simulator.amazonses.com
```
Check: each prints an id and `202`. Within a minute, `jkbase mail log --project mail-smoke` shows
`delivered` for the first and `bounced` for the second (the events came SES → SNS → SQS → the edge).
`jkbase mail suppression list --project mail-smoke` lists `bounce@simulator.amazonses.com`. The
events queue drains back to 0 and the DLQ stays at 0.

7.6 **Marketing stream (optional):** the same with `"stream":"marketing","list":"smoke"` to
`success@simulator.amazonses.com`. Check: the message carries `List-Unsubscribe` and
`List-Unsubscribe-Post`.

7.7 **A real inbox before production access** (optional, Joe's yes: a new SES identity). Verify one
of Joe's addresses as an SES email identity, send to it, and check `dkim=pass` with
`d=mailtest.joeleaver.com` and `spf=pass` for `bounce.mailtest.joeleaver.com` in the received
headers. Delete the identity afterwards.

## 8. Inbound test

8.1 Joe adds `MX 10 mx.jkbase.app` to **`mailtest.joeleaver.com` only** (never an apex: J3). The
project's `jkbase.toml` has `[mail.inbound]` with `route = "/_jkbase/mail"` and
`recipients = ["smoke"]`, and is deployed.

8.2 From a Gmail account, send to `smoke@mailtest.joeleaver.com`.

Check:
- `sudo journalctl -u jkbase-mail --since -5min` shows the session from a Google IP, `250` after
  DATA, and the dispatch.
- The app's log (`jkbase logs`, run in the project's directory) shows the POST, with `Jkbase-Mail-Auth`
  containing `spf=pass`, `dkim=pass` and `dmarc=pass`. That proves the resolver. A `temperror`
  here means the resolver is wrong (step 3.3).
- The app logs `sig ok` (the appendix app checks `Jkbase-Signature` against
  `JKBASE_MAIL_SIGNING_SECRET`).
- A message to an address not in `recipients` gets `550` at RCPT.
- The TLS line in Gmail's "show original" shows the session used STARTTLS.

Undo: remove the MX record.

## 9. VM submission test (`172.16.0.1:587`)

From the approved project's own VM (the appendix app's `/smtp-test` route, or any SMTP client in
the app, host `172.16.0.1`, port 587, no TLS):

Check:
- The app gets `250 2.0.0 queued as …`, and `jkbase mail log` shows the send under key id `smtp`
  (or under the key's id if it used `AUTH PLAIN` with the project's mail key).
- From the **host itself**, `nc -w3 172.16.0.1 587 </dev/null` prints nothing and times out (the
  weak-host `DROP`). This, plus a VM's successful session, re-proves the socket's access list on
  systemd 255.
- A VM of a project that isn't approved gets `554 5.7.1` in the banner.

## 10. DLQ alarm (Joe's yes: new AWS resources)

Nothing here exists yet. There are three new resources, all in `ca-central-1`: an SNS topic for ops
alarms, an e-mail subscription to it (Joe clicks the confirmation link AWS sends), and the alarm. A
second alarm (10.3) is also required. Cost: about $0.10/month per alarm. E-mail notifications are within the
SNS free tier.

10.1 **Topic and subscription** (AWS MCP `run_script`; replace the address):
```python
t = await call_boto3(service_name="sns", operation_name="CreateTopic", region_name="ca-central-1",
                     params={"Name": "jkbase-ops-alarms"})
await call_boto3(service_name="sns", operation_name="Subscribe", region_name="ca-central-1",
                 params={"TopicArn": t["TopicArn"], "Protocol": "email", "Endpoint": "<Joe's alert address>"})
```
Leave the topic unencrypted (or give CloudWatch a key policy). The default topic policy lets
same-account CloudWatch alarms publish. Check: `ListSubscriptionsByTopic` shows the subscription
confirmed after Joe clicks the link.

10.2 **The alarm.** `PutMetricAlarm` parameters (`cloudwatch`, `ca-central-1`, account
315720995216):
```json
{
  "AlarmName": "jkbase-mail-events-dlq-not-empty",
  "AlarmDescription": "An SES event the mail edge could not apply reached jkbase-mail-events-dlq. Find its SNS MessageId in `journalctl -u jkbase-mail` (error line), fix the cause, then redrive (docs/managed-mail-design.md §4(f)).",
  "Namespace": "AWS/SQS",
  "MetricName": "ApproximateNumberOfMessagesVisible",
  "Dimensions": [{ "Name": "QueueName", "Value": "jkbase-mail-events-dlq" }],
  "Statistic": "Maximum",
  "Period": 300,
  "EvaluationPeriods": 1,
  "DatapointsToAlarm": 1,
  "Threshold": 0,
  "ComparisonOperator": "GreaterThanThreshold",
  "TreatMissingData": "notBreaching",
  "ActionsEnabled": true,
  "AlarmActions": ["arn:aws:sns:ca-central-1:315720995216:jkbase-ops-alarms"],
  "OKActions": ["arn:aws:sns:ca-central-1:315720995216:jkbase-ops-alarms"]
}
```
`TreatMissingData: notBreaching`, because SQS stops sending metrics for an idle queue. When a
message arrives, it can take up to about 15 minutes for the metric to resume, so the alarm fires
within about 20 minutes, not 5.

10.3 **Second alarm: events not being consumed** (required since PR #166, §9 M6). The events queue
keeps messages 14 days (step 3.5). If our side is down longer, unreceived events are lost. This alarm
pages long before that. Use the same shape as 10.2 with:
```json
{ "AlarmName": "jkbase-mail-events-backlog-old",
  "AlarmDescription": "The oldest SES event in jkbase-mail-events is over 1 day old: the mail edge or server isn't consuming (retention is 14 days).",
  "MetricName": "ApproximateAgeOfOldestMessage",
  "Dimensions": [{ "Name": "QueueName", "Value": "jkbase-mail-events" }],
  "Threshold": 86400, "Period": 300, "EvaluationPeriods": 3, "DatapointsToAlarm": 3 }
```
An event the edge *holds* through our own outage (§4(f): up to 11 h per receive) also ages, so the
alarm fires during a server outage of more than a day. That is the point.

Check: `DescribeAlarms` shows both alarms in `OK` (or `INSUFFICIENT_DATA` at first).
`SetAlarmState` to `ALARM` with reason "test" sends Joe one e-mail, and the next evaluation puts it
back to `OK`. Undo: `DeleteAlarms`, `Unsubscribe`, `DeleteTopic`.

## 11. Switch-off (fastest first)

| What | Command | Effect |
|---|---|---|
| All outbound, now | `JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail outbound global-pause on --note "<why>"` | Every send is refused or held. Spooled mail waits (it expires at 24 h). `off` resumes. |
| One project | `… jkbase mail outbound pause <project> [--stream marketing]` | Just that project. |
| One project, all mail | `… jkbase mail approval revoke <project> --note "<why>"` | Its records leave DNS, its SES tenant is torn down, sends and new inbound are refused, accepted inbound is held (unless the app no longer takes it). Nothing is deleted; `approve` restores it. |
| Inbound, from outside | `sudo ufw delete allow in on eno1 to any port 25 proto tcp` | New :25 connections from the internet are dropped. Senders retry for days, so nothing is lost; mailto unsubscribes wait with them. If :25 stays shut for long, drop `JKBASE_MAIL_INBOUND_MX` (restart) so new marketing mail stops naming the mailto address. |
| The whole edge | `sudo systemctl stop jkbase-mail-smtp.socket jkbase-mail-submission.socket jkbase-mail.service` | Stop the **sockets too**. A socket left running starts the service again on the next connection. The spool stays in `/var/lib/jkbase-mail/spool`. |
| Keep it off across reboots | `sudo systemctl disable jkbase-mail.service jkbase-mail-smtp.socket jkbase-mail-submission.socket` | |
| Server side | remove `50-mail.conf`, `daemon-reload`, restart `jkbase` (step 0.3 first) | No edge socket, no publishing. |
| DNS token | roll or delete it in Cloudflare | The reconciler retries with backoff; nothing breaks. |

Turn it back on in the reverse order: enable and start the sockets, then the service, then ufw.

## After activation

- **Upgrades: the edge first, never the server first.** A new `jkbase-server` with an old edge
  loses mail. The old edge has already answered `250` to the sender (so the sender won't retry), and
  then the new server rejects what the old edge hands it (PR #174, edge trust). So upgrade the edge
  before the server, or both in the same window, edge first. An edge restart kills no builds. The
  sockets keep :25 and :587 open across it, and sessions get the 20 s drain.

  `deploy-server.sh` doesn't build `jkbase-mail` (card `cmxqd7v9r0004k8f46kc9myfq`), so on prod:
  ```bash
  cd ~/jkbase && git pull --ff-only && source ~/.cargo/env && source tools/join-ops-cgroup.sh
  cargo build --release -p jkbase-mail 2>&1 | tail -3
  sudo install -m 0755 -o root -g root target/release/jkbase-mail /usr/local/bin/jkbase-mail
  sudo systemctl restart jkbase-mail && systemctl is-active jkbase-mail
  ```
  Then run `./tools/deploy-server.sh ubuntu@54.39.17.150` from Joe's machine. Its `git pull` is
  then a no-op, so the server is built from the same commit as the edge. Never run the deploy alone
  on a commit that changes the edge/server protocol.
- Update §9's M6 row and the Overboard epic, and keep the DLQ alarm's runbook link true.
- Write the journal entry (it's a first: mail live on jkbase).

## Appendix: minimal smoke app (Bun)

The app for steps 7–9: one route takes inbound mail and logs its auth headers; one sends a message
through `172.16.0.1:587`. `server/package.json` depends on `nodemailer`.

```toml
# jkbase.toml
[project]
name = "mail-smoke"

[servers.web]
source = "./server"
port = 8080

[mail.inbound]
route = "/_jkbase/mail"
recipients = ["smoke"]
```

```js
// server/index.js
import nodemailer from "nodemailer";
import { createHash, createHmac, timingSafeEqual } from "node:crypto";
// jkbase-common/src/mail_inbound.rs `canonical`: the header values as sent, one per line.
function sigOk(h, body) {
  const ts = h.get("jkbase-mail-timestamp") ?? "";
  if (Math.abs(Date.now() / 1000 - Number(ts)) > 300) return false;
  const canon = ["jkbase-mail-v1", h.get("jkbase-mail-id"), ts, h.get("jkbase-mail-from"),
    h.get("jkbase-mail-to"), h.get("jkbase-mail-auth"), h.get("jkbase-mail-remote-ip"),
    createHash("sha256").update(body).digest("hex")].join("\n");
  const want = Buffer.from("v1=" + createHmac("sha256", process.env.JKBASE_MAIL_SIGNING_SECRET)
    .update(canon).digest("hex"));
  const got = Buffer.from(h.get("jkbase-signature") ?? "");
  return got.length === want.length && timingSafeEqual(got, want);
}
const smtp = nodemailer.createTransport({ host: "172.16.0.1", port: 587, secure: false, ignoreTLS: true });
Bun.serve({ port: 8080, async fetch(req) {
  const u = new URL(req.url);
  if (req.method === "POST" && u.pathname === "/_jkbase/mail") {
    const body = Buffer.from(await req.arrayBuffer());
    if (!sigOk(req.headers, body)) { console.log("inbound: sig BAD"); return new Response("bad sig", { status: 401 }); }
    console.log("inbound: sig ok", req.headers.get("jkbase-mail-to"), req.headers.get("jkbase-mail-auth"));
    return new Response("ok");
  }
  if (u.pathname === "/smtp-test" && u.searchParams.get("t") === process.env.SMOKE_TOKEN) {
    const r = await smtp.sendMail({ from: "smoke@mailtest.joeleaver.com",
      to: "success@simulator.amazonses.com", subject: "m6 submission", text: "hello" });
    return new Response(r.response);
  }
  return new Response("not found", { status: 404 });
} });
```
`SMOKE_TOKEN` is a project secret, so strangers can't make it send.
