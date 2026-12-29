# Server secrets as files

How to take the server's secrets out of `jkbase.service`, where every local user can read them. Written for
production. It needs the owner's yes: it restarts the server.

## Why

systemd publishes a unit's `Environment=` values over D-Bus. Any local account sees them with `systemctl show jkbase`,
and a 0600 drop-in changes nothing. An `EnvironmentFile=` is shown only as a path, and so is a secret file.

| Secret | Setting | File |
|---|---|---|
| Cloudflare API token (ACME DNS-01) | `CLOUDFLARE_API_TOKEN_FILE` | `/var/jkbase/secrets/cloudflare-api-token` |
| RFC2136 TSIG secret (ACME DNS-01) | `RFC2136_TSIG_SECRET_FILE` | `/var/jkbase/secrets/rfc2136-tsig` |
| Platform-operator admin token | `JKBASE_ADMIN_TOKEN_FILE` | `/var/jkbase/secrets/admin-token` |

The server refuses to start if such a file is missing, empty, more than one line, a symlink or anything else that isn't a
regular file, not owned by root (or the server's own user), or open in any way to group or others; and if a secret is given
both ways. The error names the setting and the path, never the value. The mail DNS token file
(`JKBASE_MAIL_DNS_TOKEN_FILE`) follows the same rules. The older settings that hold the value itself still work.

**What this does not do.** Moving a value hides it from now on; it takes nothing back from whoever could read it before.
Whether to also replace a value at its source is the owner's decision, and not part of these steps.

## Before you upgrade to a build with the `_FILE` settings

That build checks two things at boot that older ones let pass, and doesn't start if one fails. Both checks only read:

- **The mail DNS token file**, if `JKBASE_MAIL_DNS_TOKEN_FILE` is set, follows the rules above. This must print nothing
  (not set) or `600 root:root regular file` (`400` is fine too):

  ```bash
  PID=$(systemctl show -P MainPID jkbase)
  sudo sh -c 'f=$(tr "\0" "\n" < "/proc/$1/environ" | sed -n "s/^JKBASE_MAIL_DNS_TOKEN_FILE=//p")
    [ -z "$f" ] || stat -c "%a %U:%G %F" "$f"' _ "$PID"
  ```
- **A blank `CLOUDFLARE_API_TOKEN=`** now counts as none, which with `--tls` and the Cloudflare provider stops the boot. This
  must print `ok`:

  ```bash
  sudo grep -zqE '^CLOUDFLARE_API_TOKEN=[[:space:]]*$' "/proc/$PID/environ" && echo BLANK || echo ok
  ```

## Before you start

- The running server must be a build that knows the `_FILE` settings. An older one ignores them: with `--tls` it doesn't
  start without its DNS token, and it runs without an admin token. So ship the build first, by the normal release path
  and with the unit unchanged, and see it healthy. The build a refused start falls back to (`tools/start-check.sh`) should
  know them too: after that release's first good start it does.
- No secret may be a flag in `ExecStart`: a flag plus its `_FILE` is refused, and step 1 would miss a flag's value. This
  prints a yes or no per flag, never the command line. **At any `YES`, stop**: that flag must leave `ExecStart` in the same
  reload that brings its file, which these steps don't do.

  ```bash
  for f in cloudflare-token rfc2136-tsig-secret admin-token; do
    systemctl show -P ExecStart jkbase | grep -qE -- "--$f([= ]|\$)" && echo "--$f: YES" || echo "--$f: no"
  done
  ```
- Never print a value: no `systemctl cat`, no `systemctl show` without the filter below, no `cat` of a drop-in, no `set -x`.
- Set the names this host uses, here and in every new shell. Drop the TSIG one if the host has none:

  ```bash
  NAMES='CLOUDFLARE_API_TOKEN JKBASE_ADMIN_TOKEN'
  file_of() { case "$1" in
    CLOUDFLARE_API_TOKEN) echo /var/jkbase/secrets/cloudflare-api-token ;;
    RFC2136_TSIG_SECRET)  echo /var/jkbase/secrets/rfc2136-tsig ;;
    JKBASE_ADMIN_TOKEN)   echo /var/jkbase/secrets/admin-token ;;
  esac; }
  ```

## 1. Make the files

From the running server's own environment, so nobody types or sees a value. Only names and paths are in the commands:

```bash
sudo install -d -m 0700 -o root -g root /var/jkbase/secrets
PID=$(systemctl show -P MainPID jkbase)
for n in $NAMES; do
  sudo sh -c 'umask 077; set -C; tr "\0" "\n" < "/proc/$1/environ" | sed -n "s/^$2=//p" > "$3"' _ "$PID" "$n" "$(file_of "$n")"
done
```

`set -C` refuses to write over a file that is there: if one is, find out why first. For a value that isn't in the running
server, paste it instead: `sudo sh -c 'umask 077 && cat > <file>'`, then Enter and Ctrl-D.

Check, without showing a value. Each line must say `600 root:root regular file`, one line, and more than 1 byte:

```bash
for n in $NAMES; do f=$(file_of "$n"); sudo stat -c '%n %a %U:%G %F' "$f"; sudo sh -c 'wc -lc < "$1"' _ "$f"; done
```

## 2. Change the unit

The new settings go in first, the old ones out after. `UnsetEnvironment=` keeps an old value from the server for as long as
it is still in a file, so whoever reloads or restarts in between, the server gets each secret one way, never two or none.
That is also why this needs no lock.

`systemctl show -P NeedDaemonReload jkbase` must say `no`: else someone's edit is waiting, and the reload would bring it in too.

A value that was changed in the unit without a restart since is not in the files, and this step would delete it. This
compares the two by checksum and prints names only. It must print nothing; if it does, find out which value is right first:

```bash
PID=$(systemctl show -P MainPID jkbase)
for f in $(systemctl show -P FragmentPath jkbase) $(systemctl show -P DropInPaths jkbase); do for n in $NAMES; do
  sudo grep -qE "^Environment=\"?$n=" "$f" || continue
  [ "$(sudo sh -c 'sed -nE "s/^Environment=\"?$1=([^\"[:space:]]*)\"?[[:space:]]*\$/\1/p" "$2" | sha256sum' _ "$n" "$f")" = \
    "$(sudo sh -c 'tr "\0" "\n" < "/proc/$1/environ" | sed -n "s/^$2=//p" | sha256sum' _ "$PID" "$n")" ] ||
    echo "$n in $f isn't the running value, or shares its line"
done; done
```

Then:

```bash
{ echo '[Service]'; echo "UnsetEnvironment=$NAMES"
  for n in $NAMES; do echo "Environment=${n}_FILE=$(file_of "$n")"; done; } |
  sudo sh -c 'cat > "$1.new" && mv "$1.new" "$1"' _ /etc/systemd/system/jkbase.service.d/45-secret-files.conf
sudo systemctl daemon-reload
```

Paths are not secret, so `Environment=` is right for them. The running server still has its old values; from here on any
restart, by a crash too, starts it with the files.

Now delete the old assignments. This finds them, and prints file and variable names only:

```bash
sudo grep -rnoE '(CLOUDFLARE_API_TOKEN|RFC2136_TSIG_SECRET|JKBASE_ADMIN_TOKEN)=' /etc/systemd/system /run/systemd/system \
  /usr/lib/systemd/system /var/jkbase/.env /var/jkbase/*.env 2>/dev/null
```

Delete them in each file **that systemd reads** (`systemctl show -P FragmentPath -P DropInPaths -P EnvironmentFiles jkbase`).
An `Environment=` line can hold several: look at the names on it before deleting it whole. This one takes out
lines that hold a single assignment, with no copy left behind (`sed -i` without a suffix), and leaves any other line:

```bash
sudo sed -i -E '/^Environment="?(CLOUDFLARE_API_TOKEN|RFC2136_TSIG_SECRET|JKBASE_ADMIN_TOKEN)=[^[:space:]]*$/d' <file>
```

Run the `grep` again. For what is still in a file systemd reads, use `sudoedit` with nobody watching the screen. Then:

```bash
sudo systemctl daemon-reload
```

From this reload on, `systemctl show` no longer has the values.

## 3. Restart, by the normal release path

A restart kills builds in flight. Make step 0.3's check in `docs/mail-activation-runbook.md` and warn whoever builds often.

The deploy ships whatever `main` is by then. For a restart that changes only the secrets, `main` must still be the commit that
runs, and nobody may promote until the deploy is done. On the host, right before:

```bash
cd ~/jkbase && PID=$(systemctl show -P MainPID jkbase)
[ "$(git ls-remote origin refs/heads/main | cut -f1)" = "$(git rev-parse HEAD)" ] && echo same || echo MAIN MOVED
[ "$(git log -g -1 --date=unix --format=%gd | tr -dc 0-9)" -lt "$(date -d "$(systemctl show -P ActiveEnterTimestamp jkbase)" +%s)" ] &&
  echo same || echo PULLED SINCE THE START
sudo cmp "/proc/$PID/exe" target/release/jkbase-server && echo same
```

It must say `same` three times: the checkout is `main`, it was pulled before the server started, and the program on disk is the
one that runs. If not, stop: the restart would be a release too, and needs what a release needs.

Then run `tools/deploy-server.sh <ssh-target>` from the workstation: it takes the restart lock, marks the restart as an
upgrade so that the VMs live on, and waits for the API. Never a bare `systemctl restart`.

If the server refuses a file, the deploy ends with `jkbase service is not active` and the journal, which names the setting and
the path. To see it again, on the host:

```bash
sudo journalctl -u jkbase -n 30 --no-pager
```

Production is down until the file is right or you have gone back (below), so do one at once. The unit has `Restart=on-failure`
and tries again every few seconds: once the file is fixed it starts by itself. Then run the deploy again when the API
answers, as it stopped before its last steps.

## 4. Verify

As an **unprivileged** user (`sudo -u nobody`), names only. `sed` cuts each value off before anything is printed:

```bash
sudo -u nobody systemctl show jkbase -p Environment --value | tr ' ' '\n' | sed -n 's/^"\{0,1\}\([A-Za-z_][A-Za-z0-9_]*\)=.*/\1/p' | sort
sudo -u nobody systemctl cat jkbase 2>/dev/null | grep -oE '(CLOUDFLARE_API_TOKEN|RFC2136_TSIG_SECRET|JKBASE_ADMIN_TOKEN)='
sudo -u nobody systemctl show jkbase -p ExecStart --value | grep -oE -- '--(cloudflare-token|rfc2136-tsig-secret|admin-token)[= ]'
for n in $NAMES; do sudo -u nobody test -r "$(file_of "$n")" && echo "READABLE: $n"; done
```

The first shows the `_FILE` names and none of the three without `_FILE`. The other three print nothing. Then check that the
secrets work:

- **Admin token:** `jkbase backup-status`, with the token in `$JKBASE_ADMIN_TOKEN` on the operator's own machine, answers.
- **Cloudflare token:** a journal without ACME errors proves nothing, as the server uses the token only when a certificate is
  due. Ask Cloudflare. This only reads, hands the token to `curl` on stdin, and prints just the status:

  ```bash
  ZONE=$(sudo sh -c 'tr "\0" "\n" < "/proc/$1/environ" | sed -n "s/^CLOUDFLARE_ZONE_ID=//p"' _ "$(systemctl show -P MainPID jkbase)")
  sudo sh -c '{ printf "header = \"Authorization: Bearer "; tr -d "[:space:]" < "$1"; printf "\"\n"; } |
    curl -q -sS -o /dev/null -w "%{http_code}\n" --config - "https://api.cloudflare.com/client/v4/zones/$2/dns_records?per_page=1"' \
    _ "$(file_of CLOUDFLARE_API_TOKEN)" "$ZONE"
  ```

  `200`: the token is valid and reads this zone's records. That it may also write them shows only at the next certificate.
  Anything else: the token or the zone id (is `$ZONE` empty?) is wrong. It works right after step 1 too, before anything changed.
- **TSIG secret:** nothing here proves it; the next certificate does.

## 5. Delete the leftover copies

Only after step 4 passes. The `grep` of step 2 again, over everything under those directories, finds `.bak`, `.old`, `~` and
`.dpkg-*` copies that systemd doesn't read but a user may. Also look for copies made by hand:

```bash
sudo grep -rlE '(CLOUDFLARE_API_TOKEN|RFC2136_TSIG_SECRET|JKBASE_ADMIN_TOKEN)=.' /etc /var/jkbase/*.env* /var/jkbase/.env* \
  /root /home/*/.bash_history /var/backups /tmp /var/tmp 2>/dev/null
```

It prints paths only. For each: a drop-in that is now empty or an old copy goes (`sudo rm`); a file with other
settings loses just that line. A file that isn't one of these is someone's: ask first. The three files in
`/var/jkbase/secrets` don't match, as they hold no name. Copies in host backups or disk snapshots stay.

## Going back

**Before starting a build older than the `_FILE` settings, always go back first.** Not to `Environment=`: a root-only
`EnvironmentFile` works with every build and shows only its path.

```bash
for n in $NAMES; do sudo sh -c 'printf "%s=%s\n" "$1" "$(cat "$2")"' _ "$n" "$(file_of "$n")"; done |
  sudo sh -c 'umask 077; cat > /var/jkbase/secrets/server.env'
printf '[Service]\nEnvironmentFile=/var/jkbase/secrets/server.env\n' |
  sudo sh -c 'cat > "$1.new" && mv "$1.new" "$1"' _ /etc/systemd/system/jkbase.service.d/45-secret-files.conf
sudo systemctl daemon-reload
```

This works from any point of step 2 on. `printf` is built into the shell, so no value is in an argument. Don't look at the loop's output on a terminal: keep the pipe.
Writing over `45-secret-files.conf` takes the `_FILE` settings and `UnsetEnvironment=` out, as both ways are refused. Restart as
in step 3. If the server is down over a refused file, it starts by itself after the reload.

**Moving again.** Skip step 1: the files are still there, and it refuses to write over them. If you went back because a file
was refused, it is still as it was. Run step 1's check, and for a wrong mode or owner first
`sudo chown root:root <file>` and `sudo chmod 600 <file>`, or the next start is refused too. A file refused for
anything else, or whose value was changed in `server.env` since: `sudo rm <file>`, and step 1 makes it again from the running
server. Then steps 2 to 4. Once step 4
passes, `sudo rm /var/jkbase/secrets/server.env`.
