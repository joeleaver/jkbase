#!/bin/bash
# Install the check that runs before each start of jkbase-server and the mail edge
# (docs/start-check.md). Restarts nothing: it judges from the next start on. Idempotent.
#
#   sudo tools/install-start-check.sh
#
# The edge's drop-in is installed even where the edge isn't yet, so that it never starts unjudged.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
CHECK=/usr/local/sbin/jkbase-start-check

unit_exists() { [ "$(systemctl show -p LoadState --value "$1")" = loaded ]; }

# What runs now must pass, or its next crash would be an outage: judged before anything changes.
# This also keeps the first copy.
unit_exists jkbase.service && bash "$HERE/start-check.sh" check server
unit_exists jkbase-mail.service && bash "$HERE/start-check.sh" check edge

install -D -m 0755 -o root -g root "$HERE/start-check.sh" "$CHECK"
for pair in server:jkbase.service edge:jkbase-mail.service; do
    dir="/etc/systemd/system/${pair#*:}.d"
    mkdir -p "$dir"
    # `+`: as root and outside the unit's sandbox. The edge's user can't see /var/jkbase at all.
    cat > "$dir/05-start-check.conf" << DROPIN
# From tools/install-start-check.sh; why: docs/start-check.md. Removing it risks losing mail.
[Service]
ExecStartPre=+$CHECK check ${pair%%:*}
DROPIN
    chmod 0644 "$dir/05-start-check.conf"
done
systemctl daemon-reload

for unit in jkbase.service jkbase-mail.service; do
    unit_exists "$unit" || continue
    systemctl show -p ExecStartPre --value "$unit" | grep -qF "$CHECK" ||
        { echo "ERROR: $unit doesn't run the check" >&2; exit 1; }
done
echo "Start check installed."
