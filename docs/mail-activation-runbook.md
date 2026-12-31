# Managed mail: production activation runbook (M6)

Turns on managed mail on the single prod host (`ubuntu@54.39.17.150`, OVH, `eno1` =
`54.39.17.150`). Design and threat model: `docs/managed-mail-design.md` (§4 "As built" lists, §9
M6). Each step has a **check** (how you know it worked) and an **undo**. Run the steps in order.
Stop at the first check that fails.

**Done on the hosted platform: mail for apps is live since 2026-12-29** ([Record](#record)). Mailboxes came after
([mail VMs](mail-vm.md), [client ports](mailbox-client-ports.md)). The sections below say what was so on the day.

Written 2026-12-16, brought up to date 2026-12-29 (UTC) from read-only checks ("Starting state").
Re-read the starting state on the day: if any of it has changed, stop and fix this document first.
What has really been run is in "Record", at the end.

## Joe's choices (made 2026-12-28)

| # | Choice | Decided |
|---|---|---|
| J1 | **Where the mail DNS records live** | **B:** suffix `m.jkhost.app`, in the separate `jkhost.app` zone. A Cloudflare token can't be narrowed below a zone, so a leaked mail token reaches only `jkhost.app`, never `api.` or `storage.`. **Fixed from the first verified mail domain on:** tenant CNAMEs point into the suffix, so changing it means every tenant re-publishes their records. |
| J2 | When | Any hour except 05:45 to 06:45 UTC (the backup keeper). One `jkbase` restart (step 4), which can be a release's own. Each restart kills in-flight builds (step 0.3). |
| J3 | Test project and domain | Project `mail-smoke`, domain `mailtest.joeleaver.com`. The apexes `joeleaver.com`, `willleaver.com` and `penneyknightly.com` receive their mail at Google, so **never point an apex MX at jkbase.** |
| J4 | First real senders | Joe's projects, then lost-conn (D11), after step 8 passes. Not part of the switch-on. |

SES production access was **granted 2026-12-21**: 50,000 messages a day, 14 a second, `ca-central-1`.

Values used below:

| Value | |
|---|---|
| `SUFFIX` | `m.jkhost.app` (at least three labels: `MailDnsGuard::new` refuses bare `jkhost.app`) |
| `ZONE_ID` | the zone id of `jkhost.app`, from its overview page in the Cloudflare dashboard |
| MX host | `mx.jkbase.app`: the cert manager issues `mx.{--domain}` only (`jkbase-proxy/src/tls/mx.rs`) |

## Who does what

**Joe's hands** (nobody can do it for him):

- Create the Cloudflare token and put it on the server (step 3.1): **done** 2026-12-29. Nothing from step 4 on runs without it.
- Open TCP 25 in the OVH edge firewall (step 6.2). Without it outbound mail works, inbound doesn't.
- Click the SNS e-mail confirmation (step 10).

**Approved by Joe on 2026-12-28**, for `mail-smoke` only; an agent runs it: the restart of step 4, port 25 in ufw,
the DNS records under `mailtest.joeleaver.com`, `mx.jkbase.app` and `m.jkhost.app`, the test project's mail
approvals, the queue retention (3.5), and the alarm topic, subscription and alarms (step 10).

**Not approved:** any other project's mail, mailboxes, an MX on an apex, other AWS resources.

## Starting state (read-only checks, 2026-12-29 04:30 UTC)

What has been done since is in "Record".

Prod:

- **Code:** prod runs `386c71c0`, which has all of phase 1 (sending, port 25, submission, approval). The mail
  code has been there, inert, since 2026-12-18. The edge of that commit can't start from its unit (it refuses the key
  file as systemd hands it over): build one with [PR 347](https://github.com/joeleaver/jkbase/pull/347) merged (step 1).
- **Projects:** 38 under `/var/jkbase/hosting`, none named `m`, `mail` or `mx`.
- **Mail:** nothing installed. There is no `jkbase-mail` user, binary, unit or directory, and no `JKBASE_MAIL_*`
  setting. The journal says `mail DNS reconciler: no provider configured`.
- **Secrets:** `/var/jkbase/secrets` didn't exist, so there was no DNS token. `jkbase.service` keeps its settings in
  drop-ins under `/etc/systemd/system/jkbase.service.d/`. From PR #340 on, the server checks the token file at boot
  ([server-secret-files.md](server-secret-files.md)): a regular file, one line, owned by root, closed to others.
  Step 3.1 makes it so.
- **Ports:** nothing listens on 25, 465, 587 or 9097.
- **Firewall:** ufw allows 22, and 80/443 on `eno1` only. The bridge rules for 587 are in place (`JKRUNFW` accepts
  it, `INPUT` drops it off the bridge). **Port 25 is dropped before it reaches the server,** by all signs in OVH's edge firewall: from two outside places a connection to 443
  reached `eno1` and one to 25 never did (packet capture).
- **systemd 255.** The submission socket's access list (§4(d) "As built in M3") was checked on 259; step 9
  re-proves it here.
- **DNS from the host:** systemd-resolved, upstream OVH `213.186.33.99`, works. Over UDP the host reaches no other
  resolver (`1.1.1.1` and `9.9.9.9` time out; over TCP they answer), so run every `dig @9.9.9.9` below from another
  machine. The server's own checks of public records use DNS over HTTPS, which works.
- **Public DNS:** `mail.jkbase.app` has its own A record. `mx.jkbase.app` resolves only through the wildcard until
  step 5. Nothing is under `m.jkhost.app` but the zone's wildcard. `jkbase.app` has no MX, SPF or DMARC record. Its zone
  holds another service's records, `resend._domainkey.m`, `send.m` and `rsend.m`: never touch them.
- **Builds:** none running.
- **CLI:** the released `jkbase` 0.2.1 has no `mail` command. Build one from the deployed commit
  (`cargo build --release -p jkbase-cli`) for every `jkbase mail` line below.

AWS (account 315720995216, `ca-central-1`; **read 2026-12-16**, re-read before step 3.5), all as §4(f) "As built in M2" lists them:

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
  `~/.jkbase/mail/ses-control.env`. It allows `ses:GetEmailIdentity` on `identity/*`, which mailboxes need (re-read
  2026-12-29 04:40 UTC).
- SES: production access (above). No tenants or configuration sets (the sandbox proofs were cleaned up). One
  identity, `jkhost.app`, made for the production-access review.
- CloudWatch: no alarms in the region.

## 0. Pre-checks (0.1 to 0.3 again right before step 4)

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

## 1. Build and install the `jkbase-mail` binary

`deploy-server.sh` doesn't build or install `jkbase-mail`, so do it by hand, in `~/jkbase`, **on the commit the
server runs**: after a release, not before it. That commit must contain [PR 347](https://github.com/joeleaver/jkbase/pull/347)
(`git merge-base --is-ancestor <its merge commit> HEAD && echo yes`), or the edge won't start; 3.4 installs the units from
the same checkout. This first time no edge is running, so the order between server and
edge doesn't matter. On every later upgrade it does (see "After activation").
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

## 2. Deploy the host: done

The mail code has been on prod since 2026-12-18, so mail needs no release of its own. These two checks stay:
- `sudo iptables -S JKRUNFW | grep 587` shows the `ACCEPT` rule, and
  `sudo iptables -S INPUT | grep 587` shows the weak-host `DROP`.
- `git -C ~/jkbase log --oneline -1` shows the commit the server was built from.

## 3. Edge prerequisites (no restart, nothing listening yet)

3.1 **Cloudflare token (Joe's hands).** In the Cloudflare dashboard, go to My Profile → API Tokens →
Create Token → Custom token:
- Permissions: **Zone · DNS · Edit** and **Zone · Zone · Read** (the reconciler reads the zone's name
  to check the suffix is inside it).
- Zone resources: **Include · Specific zone ·** `jkhost.app`.
- Client IP filtering: **Is in** `54.39.17.150` **and** `2607:5300:203:2896::1`. Prod reaches
  `api.cloudflare.com` over IPv6, so an IPv4-only filter fails the reconciler's zone check, and it
  then retries forever and publishes nothing. With both, the token works only from prod.
- No expiry, or one with a reminder card on Overboard.

Store it on the server. This asks for the token without showing it, and keeps it out of the shell's history:
```bash
ssh -t ubuntu@54.39.17.150 'sudo install -d -m 0700 -o root -g root /var/jkbase/secrets && read -rsp "Paste the token, then Enter: " T && printf "%s\n" "$T" | sudo sh -c "umask 077; cat > /var/jkbase/secrets/mail-dns-token" && echo " saved"'
```
Then, on the server (an agent can do this part):
```bash
sudo stat -c '%a %U:%G' /var/jkbase/secrets/mail-dns-token            # 600 root:root
sudo sh -c 'printf "Authorization: Bearer %s\n" "$(cat /var/jkbase/secrets/mail-dns-token)" \
  | curl -s -H @- https://api.cloudflare.com/client/v4/user/tokens/verify' | grep -o '"status":"[a-z]*"'
sudo sh -c 'printf "Authorization: Bearer %s\n" "$(cat /var/jkbase/secrets/mail-dns-token)" \
  | curl -s -H @- https://api.cloudflare.com/client/v4/zones/ZONE_ID' | grep -o '"name":"[^"]*"' | head -1
```
Check: `600 root:root`, `"status":"active"`, and the zone name is `jkhost.app`. `printf` is a shell builtin, so the
token never shows up in `ps`. Record its existence (not its value) in Pimble Personal/Keys. Never use the token in
`~/dev/dns-migration/.cf_token` for this. Undo: delete the file and roll the token in Cloudflare.

3.2 **User, directories, SES keys.** From Joe's machine (the key files are in `~/.jkbase/mail/`):
```bash
ssh ubuntu@54.39.17.150 'sudo useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin jkbase-mail && id -u jkbase-mail'
ssh ubuntu@54.39.17.150 'sudo install -d -m 0700 -o root -g root /etc/jkbase-mail /var/jkbase/secrets'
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
resolved's own upstream) in step 3.4 instead. No other resolver answers this box over UDP. The
real proof is step 8's `spf=pass dkim=pass`.

3.4 **Units.** Install them, but don't enable them yet:
```bash
cd ~/jkbase
sudo install -m 0644 tools/units/jkbase-mail.service tools/units/jkbase-mail-smtp.socket \
  tools/units/jkbase-mail-submission.socket /etc/systemd/system/
```
Then add the activation drop-in. It is the unit's `ExecStart` with the submission flags (M3) added,
and it hands the service the submission socket: the unit file has both only as comments, and says they go on together.
```bash
sudo install -d -m 0755 /etc/systemd/system/jkbase-mail.service.d
sudo tee /etc/systemd/system/jkbase-mail.service.d/10-activation.conf >/dev/null <<'EOF'
[Service]
Sockets=jkbase-mail-submission.socket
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
for these units, and `systemctl show -P Wants jkbase-mail` names both sockets (there is no `Sockets` property to ask for). Undo: remove the four files, then `daemon-reload`.

3.5 **Events queue retention: 4 → 14 days.** Since PR #166 the edge's freshness window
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

## 4. Turn the server's mail side on (the one restart)

**Not before 3.1's check has passed.** With `50-mail.conf` in place and no token file, the next restart, whoever makes it,
leaves the server down. So write the drop-in only when the restart follows at once.

4.1 **Server settings.** Use a root-only `EnvironmentFile`, so the values stay out of
`systemctl show`. Put in the uid from step 3.2 and the `ZONE_ID`:
```bash
sudo sh -c 'umask 077 && cat > /var/jkbase/mail.env' <<'EOF'
JKBASE_MAIL_SOCKET=/run/jkbase/mail-edge/policy.sock
JKBASE_MAIL_EDGE_UID=UID_HERE
JKBASE_MAIL_EDGE_ADDR=127.0.0.1:9097
JKBASE_MAIL_SES_REGION=ca-central-1
JKBASE_MAIL_SES_CONTROL_CREDENTIALS_FILE=/var/jkbase/secrets/ses-control
JKBASE_MAIL_SES_EVENTS_TOPIC_ARN=arn:aws:sns:ca-central-1:315720995216:jkbase-mail-events
JKBASE_MAIL_INBOUND_MX=mx.jkbase.app
JKBASE_MAIL_DNS_SUFFIX=m.jkhost.app
JKBASE_MAIL_DNS_ZONE_ID=<ZONE_ID>
JKBASE_MAIL_DNS_TOKEN_FILE=/var/jkbase/secrets/mail-dns-token
EOF
sudo sed -i "s/^JKBASE_MAIL_EDGE_UID=UID_HERE$/JKBASE_MAIL_EDGE_UID=$(id -u jkbase-mail)/" /var/jkbase/mail.env
if ! sudo test -s /var/jkbase/mail.env || sudo grep -nE 'UID_HERE|<|=$' /var/jkbase/mail.env; then echo 'FIX mail.env (lines above, or no file): nothing was switched on'; else
  printf '[Service]\nEnvironmentFile=/var/jkbase/mail.env\n' | sudo tee /etc/systemd/system/jkbase.service.d/50-mail.conf >/dev/null
  sudo systemctl daemon-reload; echo 'settings are in'
fi
```
`JKBASE_MAIL_INBOUND_MX` is the server's `--mail-inbound-mx`. From this restart on, every marketing
message names `u-{token}@unsub.<SUFFIX>` and the reconciler publishes its MX (checked below), but
only the MX on `:25` records those unsubscribes. Set it here only because no marketing message goes
out before step 7, and `:25` answers from step 6.2. If step 6 is put off or undone, send no
marketing mail until `:25` answers again (or leave this line out and add it, with a restart, once it
does): with the flag on and the MX down, mailto unsubscribes wait in senders' queues.

4.2 **Restart.** If a release is due, its restart will do; then the server is newer than the edge from step 1, so repeat
step 1 before step 6. Otherwise run step 0.3 again, then follow the `deploy-server.sh` pattern: take the restart lock
(it can wait up to 35 minutes, silently, for a backup switch-off to finish), write the upgrade marker so VMs are re-adopted and orphaned build VMs reaped the usual way, then restart:
```bash
cd ~/jkbase && source tools/restart-lock.sh
if jkbase_restart_lock; then
  { date +%s; echo $$; } | sudo tee /var/jkbase/.upgrading >/dev/null
  sudo systemctl restart jkbase; sudo rm -f /var/jkbase/.upgrading
  for i in $(seq 120); do
    curl -sf --max-time 3 http://127.0.0.1:9090/health >/dev/null && { echo API up; break; }
    systemctl is-active --quiet jkbase || { echo 'jkbase FAILED: read the journal, then undo step 4'; sudo journalctl -u jkbase -n 30 --no-pager; break; }
    sleep 5
  done
  jkbase_restart_unlock
fi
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
  `dig +short MX unsub.<SUFFIX> @9.9.9.9`, run from another machine (prod reaches
  no outside resolver over UDP), returns `10 mx.jkbase.app.`
Undo: `sudo rm /etc/systemd/system/jkbase.service.d/50-mail.conf`, `daemon-reload`, then restart
`jkbase` (step 0.3 first). Before a second try, leave the server running without the settings for at least 6 minutes, or
the first pass asks SES for an identity under the default suffix (`unsub.m.jkbase.app`; SES only, never DNS). Once a
project is approved, use step 11's "server side" instead. The records already published stay in the zone, harmless, until you
delete the `unsub.`/`dkim`/`bounce` records under `SUFFIX` by hand. The `mx.` cert stays in
`certs/`.

## 5. The `mx.jkbase.app` A record

`mx.jkbase.app` resolves today only through the wildcard. Pin it, so a wildcard change can never
take the MX away. In Cloudflare, zone `jkbase.app`, add: type **A**, name **`mx`**, value
**`54.39.17.150`**, **DNS only (grey cloud)**, TTL 300. A proxied record can't carry SMTP.

Check, from another machine: `dig +short mx.jkbase.app A @9.9.9.9` returns `54.39.17.150`, and the Cloudflare dashboard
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

6.2 **Open :25 inbound.** In the OVH control panel (Joe's hands; the OVH key we have can't): Bare Metal Cloud → IP →
`54.39.17.150` → Edge Network Firewall. Add a rule: **Authorise, TCP, destination port 25**, above
any deny rule. On the box:
```bash
sudo ufw allow in on eno1 to any port 25 proto tcp
```
Check, from outside. Joe's home line blocks outgoing 25, so use a public checker:
`https://check-host.net/check-tcp?host=54.39.17.150:25` connects from several countries. systemd holds the port, so a connection
proves only the firewalls: `systemctl is-active jkbase-mail` and 6.1's `220` banner must hold too. If it times out, see
whether the packets arrive: `sudo tcpdump -ni eno1 'tcp dst port 25'` during the check. None: the OVH rule is missing.
Some: ufw or the socket. Undo: `sudo ufw delete allow in on eno1 to any port 25 proto tcp`, and
remove the OVH rule.
This check is the gate for marketing mail (step 4.1, `JKBASE_MAIL_INBOUND_MX`): no marketing send
before it passes.

## 7. First outbound

7.1 **Test project (J3).** The app is [tools/mail-smoke](../tools/mail-smoke/README.md). Make the A record first
(`mailtest.joeleaver.com A 54.39.17.150`, DNS only): verifying the domain before it exists wastes certificate orders.
```bash
cd tools/mail-smoke
jkbase project create mail-smoke
jkbase domain add mailtest.joeleaver.com --project mail-smoke       # prints the ownership TXT record
jkbase domain verify mailtest.joeleaver.com --project mail-smoke    # once the TXT is there
(umask 077; openssl rand -hex 32 > ~/.jkbase/mail/smoke-token)
jkbase secret set SMOKE_TOKEN="$(cat ~/.jkbase/mail/smoke-token)" --project mail-smoke
jkbase deploy
```
The secret comes before the deploy: a VM gets its secrets on a deploy or `jkbase restart`. Optional: a real inbox in the
secret `SMOKE_TO`, for step 9's `to=inbox`. Check: `https://mailtest.joeleaver.com/health`
answers `ok`. Undo: delete the project and its DNS records.

7.2 **Mail approval.** Every kind of mail needs it first; without it `domain add`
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
**Only after step 4:** before it, the printed names end in `m.jkbase.app`, which is wrong. Add the three CNAMEs
(`jk1._domainkey`, `jk2._domainkey`, `bounce`), and a DMARC record, or DMARC can't pass (neither `mailtest` nor
`joeleaver.com` has one): `_dmarc.mailtest.joeleaver.com TXT "v=DMARC1; p=none"`. Then:
`jkbase mail domain verify mailtest.joeleaver.com --project mail-smoke`. Check: the status is
verified.

7.3 **Request:** `jkbase mail outbound request --project mail-smoke --note "jkbase activation smoke test"`.

7.4 **Approve.** This is the platform-operator command. The admin token is in
`~/.jkbase/admin-token` on Joe's machine; it is read from the environment and never typed:
```bash
JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail outbound approve mail-smoke
jkbase mail outbound status --project mail-smoke
```
Check: approved. Within a few passes, the provisioner creates the SES tenants and configuration sets
(`prj-<mail_id>-tx` / `-mk`) and the BYODKIM identity, and the reconciler publishes the domain's
records under `SUFFIX`: `dig +short TXT jk1.<dom-id>.dkim.<SUFFIX> @9.9.9.9` (from another machine). Read-only on AWS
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

7.7 **The whole circle.** Once step 8.1 is done, the app is its own inbox, with no mail to anyone else:
`send smoke@mailtest.joeleaver.com`. SES delivers it to our own port 25, and the app logs SPF, DKIM and DMARC: all three
must pass. Optional, Joe's own step: send one to his inbox and read the received headers: `dkim=pass` with
`d=mailtest.joeleaver.com`, `spf=pass` for `bounce.mailtest.joeleaver.com`, and `dmarc=pass`.

## 8. Inbound test

8.1 After 6.2's check, add `MX 10 mx.jkbase.app` to **`mailtest.joeleaver.com` only** (never an apex: J3). The
project's `jkbase.toml` has `[mail.inbound]` with `route = "/_jkbase/mail"` and
`recipients = ["smoke"]`, and is deployed.

8.2 Send as in 7.7. Optional, Joe's own step: one from a Gmail account to `smoke@mailtest.joeleaver.com`.

Check:
- `sudo journalctl -u jkbase-mail --since -5min` shows the session from an Amazon SES address (Google's, for the Gmail one), `250` after
  DATA, and the dispatch.
- The app's log (`jkbase logs`, run in the project's directory) shows the POST, with `Jkbase-Mail-Auth`
  containing `spf=pass`, `dkim=pass` and `dmarc=pass`. That proves the resolver. A `temperror`
  here means the resolver is wrong (step 3.3).
- The app logs `sig ok` (the smoke app checks `Jkbase-Signature` against
  `JKBASE_MAIL_SIGNING_SECRET`).
- A message to an address not in `recipients` gets `550` at RCPT.
- For the Gmail one, the TLS line in Gmail's "show original" shows the session used STARTTLS.

Undo: remove the MX record.

## 9. VM submission test (`172.16.0.1:587`)

From the approved project's own VM, through the app's `/smtp-test` route, with the token read from a file only you can read:
```bash
printf 'X-Smoke-Token: %s\n' "$(cat ~/.jkbase/mail/smoke-token)" | curl -s -X POST -H @- 'https://mailtest.joeleaver.com/smtp-test?to=simulator'
```

Check:
- The app gets `250 2.0.0 queued as …`, and `jkbase mail log` shows the send under key id `smtp`
  (or under the key's id if it used `AUTH PLAIN` with the project's mail key).
- From the **host itself**, `nc -w3 172.16.0.1 587 </dev/null` prints nothing and times out (the
  weak-host `DROP`). This, plus a VM's successful session, re-proves the socket's access list on
  systemd 255.
- A VM of a project that isn't approved gets `554 5.7.1` in the banner.

## 10. DLQ alarm (new AWS resources)

Done on 2026-12-29, except Joe's confirmation click and the test alarm. There are three new resources, all in `ca-central-1`: an SNS topic for ops
alarms, an e-mail subscription to it (Joe clicks the confirmation link AWS sends), and the alarm. A
second alarm (10.3) is also required. Cost: about $0.10/month per alarm. E-mail notifications are within the
SNS free tier.

10.1 **Topic and subscription** (AWS MCP `run_script`). The address is Joe's: it goes to AWS only, never into git, a PR or a log:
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
| All outbound, now | `JKBASE_ADMIN_TOKEN=$(cat ~/.jkbase/admin-token) jkbase mail outbound global-pause on --note "<why>"` | Every send is refused or held. Spooled mail waits (it expires at 24 h). `off` resumes; mail goes once SES knows, see below. |
| One project | `… jkbase mail outbound pause <project> [--stream marketing]` | Just that project. |
| One project, all mail | `… jkbase mail approval revoke <project> --note "<why>"` | Its records leave DNS, its SES tenant is torn down, sends and new inbound are refused, accepted inbound is held (unless the app no longer takes it). Nothing is deleted; `approve` restores it. |
| Inbound, from outside | `sudo ufw delete allow in on eno1 to any port 25 proto tcp` | New :25 connections from the internet are dropped. Senders retry for days, so nothing is lost; mailto unsubscribes wait with them. If :25 stays shut for long, drop `JKBASE_MAIL_INBOUND_MX` (restart) so new marketing mail stops naming the mailto address. |
| The whole edge | `sudo systemctl stop jkbase-mail-smtp.socket jkbase-mail-submission.socket jkbase-mail.service` | Stop the **sockets too**. A socket left running starts the service again on the next connection. The spool stays in `/var/lib/jkbase-mail/spool`. |
| Keep it off across reboots | `sudo systemctl disable jkbase-mail.service jkbase-mail-smtp.socket jkbase-mail-submission.socket` | |
| Server side | in `/var/jkbase/mail.env`, take out `JKBASE_MAIL_SOCKET`, `_EDGE_UID`, `_EDGE_ADDR`, `_DNS_ZONE_ID` and `_DNS_TOKEN_FILE`; restart `jkbase` (step 0.3 first) | No edge socket, no publishing. SES set-up stays in step with the store, and jkbase's own mail identity keeps its key. |
| Server side, SES too | also take out the two `JKBASE_MAIL_SES_CONTROL…`/`_EVENTS…` lines, but **keep `JKBASE_MAIL_DNS_SUFFIX`** | Until SES is back, change no approval, pause or mail domain: see below. |
| DNS token | roll or delete it in Cloudflare | The reconciler retries with backoff; nothing breaks. |

Turn it back on in the reverse order: the server's settings, then enable and start the sockets, then the service, then ufw.

**After lifting a pause** mail is accepted at once, but goes only when SES knows too: the server tells it up to about 30 s
later (one provisioning pass per 30 s). Until then the mail waits, usually for less than a minute. Mail that was held longer
is asked about less often, every 5 min at most, so it can go up to 5 min after SES is ready. `jkbase mail log` says
`waiting:` and why (with a CLI from before the fix: only `authorized`); that reason is as old as the last time the edge asked,
so it can still say `paused` for up to 5 min after the lift. The pass has run when `jkbase`'s log shows
`mail provisioning pass` with `pause_changes` above 0. **Needs edge and server at `3ec61d18` or later** (production since
2026-12-29, 12:23 UTC). Going back before it brings the fault back: mail sent in that first half minute fails for good with
`MessageRejected`, so wait a minute before sending.

**Why not simply remove `50-mail.conf`?** Two side effects, read from the code (2026-12-29), to be fixed there:
- Without the suffix the server falls back to `m.<domain>` and replaces its one stored mail identity
  (`ensure_platform_identity`). Switching on again makes a new DKIM key. SES gets it within about 5 minutes and DNS is
  updated in its own loop, and resolvers may hold the old key for its TTL (300 s). In between, jkbase's own letters from
  `unsub.<SUFFIX>` (re-subscribe confirmations, notices about held mail) can fail DKIM. Apps' mail has its own keys and isn't affected.
- Without the SES settings a stand-in provider records every set-up step as done without calling SES. A domain
  added then is never created at SES; a project revoked then leaves its tenant there; a pause set then holds in jkbase but not at SES.

## After activation

- **Restoring the control store: stop the edge first** (the three units of step 11's "whole edge"), so that no mail is
  judged against a store that is being replaced. The edge doesn't start a stopped `jkbase`: its unit only orders itself
  after it (`After=`, since PR 347).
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
  sudo jkbase-start-check judge edge    # must pass before the restart
  sudo systemctl restart jkbase-mail && systemctl is-active jkbase-mail
  ```
  Then run `./tools/deploy-server.sh ubuntu@54.39.17.150` from Joe's machine. Its `git pull` is
  then a no-op, so the server is built from the same commit as the edge. Never run the deploy alone
  on a commit that changes the edge/server protocol.
- Keep the DLQ alarm's runbook link true.

## Record

All times UTC, 2026-12-29.

| Step | What | Result |
|---|---|---|
| 0 | Pre-checks, read-only (04:26) | Passed. |
| 3.1 | Cloudflare token on the server (04:31) | `600 root:root`, active, sees only `jkhost.app`, no expiry, works only from the host's two addresses. A write hasn't been tried. |
| 3.2 | User `jkbase-mail` (uid 995), the two SES key files | Both `600 root`, 2 `AWS_` lines each. |
| 3.3 | The resolver under the edge's sandbox | Gmail's MX came back. |
| 6.2 | Port 25 from outside, before anything was opened (about 04:35) | Three places timed out and no packet arrived: the OVH rule was not in effect. |
| 6.2 | The same after the OVH rule was made (about 04:55) | Packets from three places reached `eno1`; ufw, still closed, dropped them. |
| 3.5 | Events queue retention (04:50) | 1209600, read back. The queue and its DLQ were empty. |
| 5 | A record for `mx.jkbase.app` | In place. |
| 7.1 | Project `mail-smoke`, `SMOKE_TOKEN`, DNS records (A, ownership, DMARC), domain verified (about 04:43) | Domain active. App not deployed. |
| Rehearsal 1 | Steps 3.4 and 6.1 on a test machine (systemd 259) | Units verified; the sockets opened; the edge didn't start (key file mode, fixed in PR 347). |
| Rehearsal 2 | Step 4 in the release lab, with dummy keys and no way out | The server started with the settings, refused a loose token file, went back, on again, and off again. About 7,850 visits, none failed. |
| Rehearsal 3 | Step 6.1 and the whole edge's switch-off, against that server (05:46) | The edge started, answered on :25 through the server, outlived a restart of the server, restarted, and stopped cleanly. Not covered: AWS, a VM on :587, systemd 255. |
| 10 | SNS topic and both alarms | Created and read back; both `OK` after the tests. The e-mail subscription waits for Joe's click. |

| 4 | Settings written 07:09:51, restart 07:11:26 | DNS provider ready, 4 records created, 0 failed. Certificate for `mx.jkbase.app` arrived (to 2027-03-29). SES identity for `unsub.m.jkhost.app` created 07:16:37. |
| 1 | Edge built from `9f597abb`, in a checkout of its own (`~/jkbase-mail-src`), not `~/jkbase` | 3 min 56 s. The server went to the same commit at 07:24:01. |
| 3.4 | Units installed (07:30:13) | Verified; the drop-in differs from the unit only by the submission flags. |
| 6.1 | Edge started and enabled (07:30:24) | All three units active, right addresses, STARTTLS certificate installed, no errors, `jkbase` untouched. |
| 6.2 | ufw opened for port 25 (about 07:32) | 4 of 6 outside places connected; 2 timed out. A foreign recipient gets `550 relay not permitted`. |
| 7.1 to 7.4 | App deployed, mail approved, domain added and verified, outbound approved (07:32 to 07:34) | SES tenants and identity created, 3 records published, 0 failed. Read at SES afterwards: verified, DKIM `SUCCESS`, MAIL FROM `SUCCESS`. |
| 7.5 | Simulator sends (07:36 and 07:37) | `delivery` and `bounce` in the mail log; the bounce address is suppressed. After all the tests, the events queue and its DLQ were both empty. |
| 7.6 | Marketing to the simulator (07:39) | Delivered. The `List-Unsubscribe` headers weren't read. |
| 7.7, 8 | The app to its own address, by the API and by :587 (07:37) | Both arrived signed (`sig ok`), with SPF, DKIM (`d=mailtest.joeleaver.com`) and DMARC passing. An address not in `recipients` gets `550`. SES also mails a bounce notice to the `from` address, so the app gets those too. |
| 9 | :587 from the app's VM (07:37) | `250 2.0.0 queued`, delivered. From the host itself: nothing. Not tried: an unapproved project's VM. |
| 11 | Global pause on and off (07:38) | On: sends get 401. Off: the first two messages were rejected by SES for good (see step 11). Fine from 07:39 on. |
| 11 | Whole edge stopped and started (07:38) | All ports closed, `mail.jkbase.app` answered 502, clean stop; back in seconds, same `jkbase` process. |
| 11 | Project pause with the fix, edge and server on `3ec61d18` (12:29 to 12:40), real SES, `mail-smoke` only | While paused: sends get 401. Two messages sent within 5 s of the lift: delivered, the app's own 2 s after it was sent. Two more, caught by a second pause while they waited: held, with the reason in the log's API; the app's own arrived 42 s after the lift. Each went out once. |

Not run: the test alarm (it waits for Joe's click), a message to a real inbox or from Gmail (optional, Joe's), and on
production the other rows of step 11: revoke, closing ufw, disabling the units, the server side
(rehearsed in the lab only) and the DNS token.
