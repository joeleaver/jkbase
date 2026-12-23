# The keeper: looking after the off-server backups

The server sends encrypted copies to the backup buckets and can only add to them. `jkbase-keeper` is the
separate program that extends their locks, checks them and deletes the old ones. Why it is built this way:
[cold-storage-tier-design.md](cold-storage-tier-design.md), "The life of a copy" and "What the keeper trusts".

**Status:** this version can't check copies yet. Checking opens tenants' data, which must happen in a throwaway
microVM, and that part isn't in the program. Until it is, every run extends locks, deletes nothing, says so in its
report, and ends with an error.

## What one run does

1. Lists both buckets: every version, its lock, every record, note and part list.
2. Extends locks: every kept copy, and all it names, to the day it may go. Never more than 30 days ahead.
3. Deletes what is due, **if `deletion = true`** and nothing below blocks it.
4. Checks copies, within the day's limits, the item that has waited longest first.
5. Writes a signed report for the server, then its own notes.

Killed at any point, the next run carries on. Two runs at once are refused.

**What it deletes:** a copy 30 days after its upload (2 days in the hourly bucket), but never the newest good copy of an
item, or the newest if none has passed. A deleted project's copies go 30 days after its retire note. A file goes when its
lock is over and no copy still in the bucket names it.

**What stops all deletion** (locks are still extended, except when the clock is in doubt):

| In the report | What to do |
|---|---|
| not every item has been checked since the notes began | Wait. On the first run, or after its notes were lost, it checks every item first. |
| part of a listing or a lock couldn't be read | Nothing, if it is gone the next day. Otherwise check the key's permissions. |
| a record can't be opened | It is damaged, junk, or written by a newer server: then **update the keeper**. Nobody knows what it names, so nothing at all is deleted. If you are sure it is worthless, add `name@version`, as the report gives it, to `discard_records`. |
| a copy that was good now lacks files, or copies are gone whose locks still run | **Someone or something else is deleting.** Look into it before anything else. |
| no copies at all were found | Wrong bucket, or worse. |
| the clock disagrees with the provider's, or is before the last run | Set the clock. If a past run had a clock set in the future, move the `notes` file away: everything is then checked again. |

**Junk can stop deletion.** The server's key can upload anything, so a broken or broken-into server can write records nobody
can open. That costs money, as old copies stay, but loses nothing. The alert names each object (the first 20, and how many).

**A kind of copy this keeper can't check** is never called good or bad. Its newest copy is kept, older ones go after their 30
days, and the report says so every day: update the keeper. After lost notes, such an item also holds up all deletion, since
it can't be checked again.

## Keys

Five secrets, none shared with the server:

| File | Made with | Its other half |
|---|---|---|
| `identity` | `new-key --kind keeper` | `keeper_recipient` in the server's backup config |
| `signing` | `new-key --kind signing` | `keeper_report_key` in the server's backup config, which checks reports with it |
| the recovery key, **never on the server** | `new-key --kind recovery` | `recovery_recipient` in the server's backup config |
| `nightly`, `hourly` | at the provider | one key per bucket, below |

`new-key` writes the private half to a new file only you can read, never over an existing one, and prints only the public
half, as the line for the config. It needs no config, no network and no root.

**Make the recovery key on your own computer:**

```bash
cargo build --release -p jkbase-keeper
target/release/jkbase-keeper new-key --kind recovery --out recovery.key
```

Put the printed line in the server's backup config and store the file as the design says ("Encryption and keys"). To check
a stored one against the config later:

```bash
jkbase-keeper public-key --kind recovery recovery.key
```

The same file is what `restore-control`, `restore-db` and `restore-files` take as `--recovery-key-file`.

The server's host key is made the same way (`--kind host`), on the server. It has no public half.

**The provider's keys.** Each has a policy for its one bucket: `s3:ListBucket`, `s3:ListBucketVersions`,
`s3:GetObject`, `s3:GetObjectVersion`, `s3:GetObjectRetention`, `s3:PutObjectRetention`, `s3:DeleteObject` and
`s3:GetBucketObjectLockConfiguration`. The last lets it notice a bucket whose default lock was changed. Never
`s3:BypassGovernanceRetention` or `s3:PutBucketObjectLockConfiguration`.

## Install

Nothing installs or enables the keeper for you.

```bash
sudo useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin jkbase-keeper
sudo install -m 0755 target/release/jkbase-keeper /usr/local/bin/
sudo install -d -m 0750 -o root -g jkbase-keeper /etc/jkbase-keeper
sudo install -d -m 0700 -o jkbase-keeper -g jkbase-keeper /etc/jkbase-keeper/keys
sudo -u jkbase-keeper jkbase-keeper new-key --kind keeper --out /etc/jkbase-keeper/keys/identity
sudo -u jkbase-keeper jkbase-keeper new-key --kind signing --out /etc/jkbase-keeper/keys/signing
# The provider's two keys: AWS_ACCESS_KEY_ID=… and AWS_SECRET_ACCESS_KEY=…, one per line.
sudo install -m 0600 -o jkbase-keeper -g jkbase-keeper /dev/null /etc/jkbase-keeper/keys/nightly
sudo install -m 0600 -o jkbase-keeper -g jkbase-keeper /dev/null /etc/jkbase-keeper/keys/hourly
sudo install -m 0644 tools/units/jkbase-keeper.service tools/units/jkbase-keeper.timer /etc/systemd/system/
```

`/etc/jkbase-keeper/config.toml`, owned by root, mode 0644:

```toml
endpoint = "https://s3.example.com"
region = "region"
bucket = "nightly-bucket"
credentials_file = "/etc/jkbase-keeper/keys/nightly"
identity_file = "/etc/jkbase-keeper/keys/identity"
signing_key_file = "/etc/jkbase-keeper/keys/signing"

deletion = false          # the switch

# With their defaults:
# state_dir = "/var/lib/jkbase-keeper"
# report_dir = "/var/lib/jkbase-keeper/reports"
# check_gib_per_day = 200
# check_hours_per_day = 6
# keep_free_gib = 20      # left free on the state directory's disk
# discard_records = []

[hourly]                  # endpoint and region default to the ones above
bucket = "hourly-bucket"
credentials_file = "/etc/jkbase-keeper/keys/hourly"
```

Then look before turning it on. A dry run lists what would be extended and deleted, and changes nothing. The unit makes its
state directory, so run it once first:

```bash
sudo systemctl daemon-reload
sudo systemctl start jkbase-keeper.service        # deletion is off: this extends locks and reports
sudo -u jkbase-keeper jkbase-keeper run --dry-run
sudo systemctl enable --now jkbase-keeper.timer
```

**Turning deletion on:** wait until the reports no longer say that items are unchecked, read a dry run, then set
`deletion = true`. **Turning it off** again is the thing to do whenever something looks wrong: locks are still extended, and
nothing goes. It takes effect at the next run; to stop one that is going, also `systemctl stop jkbase-keeper.service`.

## What the server does with a report

Every 15 minutes the server reads the keeper's `report_dir` and looks at everything that should be backed up. In its backup
config (`--backup-config`), before any `[section]`:

```toml
keeper_report_key = "…"                                 # the line `new-key --kind signing` printed
# keeper_report_dir = "/var/lib/jkbase-keeper/reports"  # the default
watch_token_sha256 = "…"                                # for the check outside the server, below
# set_aside_items = []                                  # "Not in the catalogue", below
```

Without `keeper_report_key` the server starts, says so in its log and status, and reads no reports: no copy is ever called
good, so slow storage never frees a local file on the strength of a backup, and nobody is told if the keeper stops. A key,
path or hash that can't be right stops the start.

- **A report counts once, in order.** The signature, the bucket, the number (above the last one taken, also after a restart)
  and the time (at most 14 days old, not to come) must be right. Anything else changes nothing and is shown as refused.
  A file that couldn't be read is tried again every time. The server holds a report in memory about twice while it checks it,
  so half a gigabyte for the largest it takes (256 MiB, some ten million files).
- **A verdict counts for the very copy it names:** its record and version must be in the server's own catalogue, of the
  project as it is registered now. Which index sequence that copy held comes from the catalogue, never from the report.
- **A copy found bad leads to a new one**: the next round sends one, within the day's limit. The owner sees it in
  `jkbase backup`, the operator below. The new copy leaves out files already stored, so if one of *those* is what is
  damaged, the next copy is found bad too, and it needs a person.

**Seeing how it stands**, for the operator: `jkbase backup-status --admin-token …` (`GET /backup/status`). The last report,
what has no good copy, how much each bucket holds, what stops deletion, large deletions, and every alert.

**What is an alert:** no valid report for 3 days; something never copied two days after it was due, with no new copy for two
days, or no good one for ten; a bad copy; whatever the keeper itself reports; a large deletion (for three days); a report
refused; the server not having looked for two hours, or having failed to. Each goes away by itself once its cause is gone, but
for the next section's.

**Mail isn't covered yet:** the server has no list of what mail to back up, so mail never copied is no alert. Once a
copy of it has been sent it counts like everything else.

### Not in the catalogue

"The keeper has alerts about N things that aren't in the server's catalogue": there are copies of something this server knows
nothing of. After an older control store was restored that is expected of whatever was first copied since: the server has
begun new copies of what still exists, and the old ones stopped. Otherwise somebody else writes to the bucket.

`jkbase backup-status` lists each, as `<item>@<when its newest copy arrived>` if none came for two days.

1. **After a restore, look for what is missing here:** a project made after that control store was saved. These copies may be
   all there is of it. A newer control-store copy, if there is one, knows it: [restore-control.md](restore-control.md).
2. **If copies still arrive, find out who sends them.** This can't be set aside. If it isn't this server, change the bucket's keys.
3. **Once nothing is missing,** put the line from the status into the backup config, and restart the server when it suits:

   ```toml
   set_aside_items = ["0123456789abcdef0123456789abcdef@1790000000"]
   ```

It is then no alert, but still counted in the status, and an alert again if another copy arrives. Nothing is deleted: the
keeper goes on keeping the last good copy.

### How a person hears

The server sends no email. Each alert is an error in its log about once a day, which nobody is told of. What tells someone is a
check that runs elsewhere, asks once a day, and fails loudly:

```bash
curl -sS --max-time 30 -w '\n%{http_code}\n' -H "Authorization: Bearer $WATCH_TOKEN" https://api.example.com/backup/watch
```

| Answer | Meaning | The check |
|---|---|---|
| `200` `{"alerts":[]}` | The server looked, and nothing is wrong. | passes |
| `200` `{"alerts":["…", …]}` | Each needs a person. | fails, and shows them |
| `503`, `Retry-After: 60`, `{"alerts":["the server just started and hasn't looked at its backups yet"]}` | It looks a minute after it starts. | asks again every minute; fails if it is still so after 15 |
| `404` | Wrong token, no `watch_token_sha256`, or backups are off. | fails |
| anything else, or nothing | | fails; it may ask again first, as for `503` |

Only a `200` with an empty `alerts` is good. A first look that takes over 15 minutes becomes a `200` with an alert.

The alerts are the server's own fixed sentences with counts and times in them, never a project, a name or the keeper's words:
those are in the server's log and in `jkbase backup-status`. Make the token with `openssl rand -hex 32`, keep it only where the
check runs, and give the server its hash (`printf %s "$WATCH_TOKEN" | sha256sum`). It opens nothing else.

## Living with it

- `systemctl status jkbase-keeper` and `journalctl -u jkbase-keeper`. A run ends with an error if there is anything to look
  at, and each reason is one line in the log and in the report.
- **Large deletions** go through without asking, but the report carries an email the same day, which the server shows and
  the outside check is told of, up to 30 days before anything
  goes: over 10% of the items or bytes, or over twice the usual day's growth.
- **Moving it to another machine:** its keys and `/var/lib/jkbase-keeper`. Without the notes it deletes nothing until it
  has checked every item again.
- `/var/lib/jkbase-keeper/work` holds a copy's plaintext while it is checked. The next run clears what a killed one left.
